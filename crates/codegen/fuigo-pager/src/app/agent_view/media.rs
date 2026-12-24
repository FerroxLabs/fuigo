//! Inline media: image/video viewer keys, playback state, media click handling, and mermaid diagram affordances.

use super::{AgentView, InlineVideoState};
use crate::app::app_view::InputOutcome;
use crate::render::SafeBuf;
use crate::terminal::overlay::{self, PostFlush};
use crate::theme::Theme;
use crossterm::event::{KeyEvent, MouseEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

/// Identity of a media file's metadata at load time, the cheap half of the negative cache's key.
/// On Unix, inode and ctime also catch a same-length in-place rewrite whose mtime is too coarse to move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaFileStamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}

/// How recently a file must have been touched for its metadata to be unable to prove it is unchanged.
///
/// Every timestamp a rewrite can move comes off a coarse clock: the kernel stamps inodes from
/// `ktime_get_coarse_real_ts64` (a jiffy, up to 10ms), and the filesystem then truncates it to its
/// own granularity — 1s on ext3 and HFS+, 2s on FAT, ~16ms on NTFS. Two writes inside one of those
/// ticks carry identical timestamps, so a same-length in-place rewrite moves no metadata field at
/// all. Past this window a later write is guaranteed to land on a different tick, so metadata alone
/// is proof again. 3s clears the coarsest of those granularities with room to spare.
const COARSE_TIMESTAMP_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// Byte budget of the inline-media byte cache; one image at or above it stays transient.
const INLINE_MEDIA_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Largest file the negative cache will read for a content digest. Above it the digest is `None`.
const MEDIA_DIGEST_MAX_BYTES: u64 = INLINE_MEDIA_CACHE_MAX_BYTES as u64;

/// Read an inline image into memory only when it is a regular file smaller than the byte cache, and never past that
/// size. A file at or above it could not be cached anyway and would be read again on every frame; a device or a huge
/// file named like an image would stall the draw thread (audit S9-F2). `None` is negative-cached like any failed load.
fn read_inline_image_capped(path: &std::path::Path, meta: &std::fs::Metadata) -> Option<Vec<u8>> {
    use std::io::Read;
    if !meta.is_file() || meta.len() >= MEDIA_DIGEST_MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(path)
        .ok()?
        .take(MEDIA_DIGEST_MAX_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    ((bytes.len() as u64) < MEDIA_DIGEST_MAX_BYTES).then_some(bytes)
}

impl MediaFileStamp {
    /// `None` when the platform reports no mtime: a `(len, no-mtime)` marker would match every future rewrite of the same length.
    /// Such failures are never negative-cached (the load is retried instead).
    pub(super) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        let modified = meta.modified().ok()?;
        #[cfg(unix)]
        let (ino, ctime) = {
            use std::os::unix::fs::MetadataExt;
            (meta.ino(), (meta.ctime(), meta.ctime_nsec()))
        };
        Some(Self {
            len: meta.len(),
            modified,
            #[cfg(unix)]
            ino,
            #[cfg(unix)]
            ctime,
        })
    }

    /// The most recent write-driven timestamp this stamp carries.
    fn newest_timestamp(&self) -> std::time::SystemTime {
        #[cfg(unix)]
        {
            let (secs, nsec) = self.ctime;
            let whole_seconds = std::time::Duration::from_secs(secs.unsigned_abs());
            let base = if secs >= 0 {
                std::time::UNIX_EPOCH + whole_seconds
            } else {
                std::time::UNIX_EPOCH - whole_seconds
            };
            let ctime = base + std::time::Duration::from_nanos(nsec.max(0) as u64);
            ctime.max(self.modified)
        }
        #[cfg(not(unix))]
        {
            self.modified
        }
    }

    /// `true` while a rewrite could still land on the same coarse tick as this stamp and leave every
    /// field of it untouched — including a timestamp in the future, which says the clocks disagree
    /// and the metadata cannot be reasoned about at all.
    fn may_hide_a_rewrite(&self, now: std::time::SystemTime) -> bool {
        now.duration_since(self.newest_timestamp())
            .map(|age| age < COARSE_TIMESTAMP_WINDOW)
            .unwrap_or(true)
    }
}

/// What decides whether the file a failed load saw is still the same file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureProof {
    /// The metadata stamp alone is proof: no write after the attempt can leave it untouched, so a
    /// frame costs one `stat` and the file is never read again.
    Stamp,
    /// The stamp may still hide a rewrite that landed after the attempt's read but on the same
    /// coarse tick, so the contents decide. `digest` is of the bytes the attempt itself used, and
    /// `attempted_at` is the checker's own clock at the attempt: once a frame has verified the bytes
    /// a full `COARSE_TIMESTAMP_WINDOW` after it, any later write must land on a new tick and the
    /// proof settles to `Stamp`.
    Contents {
        attempted_at: std::time::Instant,
        digest: [u8; 32],
    },
}

/// What a failed load recorded about the file, so a later frame can tell "still the same broken
/// file" from "rewritten since".
///
/// The metadata stamp answers that on its own once the file has settled. It cannot answer it inside
/// `COARSE_TIMESTAMP_WINDOW`, where a same-length in-place rewrite moves nothing: with metadata as
/// the only key, the entry then matched forever and the user stayed on a blank image for the rest of
/// the session — exactly the mid-write self-heal this cache is supposed to allow. In that window the
/// content decides — and it keeps deciding until a frame has confirmed it a full window after the
/// attempt, measured on the checker's clock, not the file's. The file's own timestamps cannot say
/// whether a same-tick rewrite happened AFTER the attempt: they are identical either way, and once
/// they are old enough the draw loop may have been idle for the whole interval. Only a verification
/// that post-dates every possible same-tick write settles the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailedMediaLoad {
    pub(crate) stamp: MediaFileStamp,
    pub(crate) proof: FailureProof,
}

impl FailedMediaLoad {
    /// Record a failed attempt. `stamp` is the metadata the attempt saw, `digest` the bytes it
    /// actually used, `wall` and `now` the two clocks at the moment the stamp was captured.
    ///
    /// The stamp is proof on its own when the file's newest timestamp was already a full window old
    /// at the attempt: no later write can share its tick. (This trusts the file's clock not to be
    /// BEHIND ours by more than the window; a clock that is ahead — a timestamp in the future — is
    /// handled by the checker's clock, below.) Otherwise the digest carries the proof, and `None`
    /// there means the attempt could not read the file or it is above `MEDIA_DIGEST_MAX_BYTES`:
    /// nothing content-based can ever be proven about such a file, so its stamp is trusted as it
    /// stands. For a file above the cap that leaves the same-tick same-length rewrite undetected —
    /// the cost of never reading more than the cap on the draw thread. Any other write moves the
    /// stamp and is retried as usual.
    pub(crate) fn record(
        stamp: MediaFileStamp,
        digest: Option<[u8; 32]>,
        wall: std::time::SystemTime,
        now: std::time::Instant,
    ) -> Self {
        let proof = match digest {
            Some(digest) if stamp.may_hide_a_rewrite(wall) => FailureProof::Contents {
                attempted_at: now,
                digest,
            },
            _ => FailureProof::Stamp,
        };
        Self { stamp, proof }
    }

    /// `true` when the file is provably the same one this entry failed on, so another frame may skip
    /// the decode/extraction.
    ///
    /// `digest` is a closure because reading the file is the expensive half and is wanted only while
    /// the proof still rests on the contents. `now` is the checker's clock; a verification at or after
    /// `attempted_at + COARSE_TIMESTAMP_WINDOW` settles the entry so no later frame reads the file.
    fn still_matches(
        &mut self,
        current: &MediaFileStamp,
        now: std::time::Instant,
        digest: impl FnOnce() -> Option<[u8; 32]>,
    ) -> bool {
        if self.stamp != *current {
            return false;
        }
        let FailureProof::Contents {
            attempted_at,
            digest: recorded,
        } = self.proof
        else {
            return true;
        };
        // An unreadable file proves nothing: retry, and let the attempt record what it finds.
        let Some(seen) = digest() else {
            return false;
        };
        if seen != recorded {
            return false;
        }
        // The read started at `now`; a write after it cannot share the attempt's tick once a full
        // window has passed since the attempt, so from here the stamp is proof on its own.
        if now.saturating_duration_since(attempted_at) >= COARSE_TIMESTAMP_WINDOW {
            self.proof = FailureProof::Stamp;
        }
        true
    }
}

/// Digest of `bytes`, as recorded for a failed load.
fn media_bytes_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Digest of the bytes an image attempt read, or `None` above `MEDIA_DIGEST_MAX_BYTES` so hashing
/// keeps the same bound as reading.
fn media_digest_of_bytes(bytes: &[u8]) -> Option<[u8; 32]> {
    (bytes.len() as u64 <= MEDIA_DIGEST_MAX_BYTES).then(|| media_bytes_digest(bytes))
}

/// Digest of a media file read straight from disk, in fixed-size chunks so a large video is never
/// pulled into memory whole. `None` when the file cannot be read, or when it is larger than
/// `MEDIA_DIGEST_MAX_BYTES`: this runs on the draw thread, so the read is bounded by the cap rather
/// than by the file (a 1 GiB file costs one `fstat` here, not ~400ms of hashing per frame).
fn media_file_digest(path: &std::path::Path) -> Option<[u8; 32]> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MEDIA_DIGEST_MAX_BYTES {
        return None;
    }
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
    }
    Some(*hasher.finalize().as_bytes())
}

/// Insert `bytes` into the bounded cache, evicting arbitrary entries to fit.
/// An oversized payload (at or above `max_bytes`) is returned to the caller instead of inserted.
/// It is used transiently for the current transmit/place.
/// One giant image can thus neither flush the whole cache nor accumulate unbounded bytes across frames.
fn cache_inline_media_bytes(
    cache: &mut std::collections::HashMap<crate::prompt_images::MediaKey, Vec<u8>>,
    key: &crate::prompt_images::MediaKey,
    bytes: Vec<u8>,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if bytes.len() >= max_bytes {
        return Some(bytes);
    }
    let mut total: usize = cache.values().map(Vec::len).sum::<usize>() + bytes.len();
    while total > max_bytes {
        // HashMap iteration order is arbitrary; treat as random eviction.
        let Some(victim) = cache.keys().next().cloned() else {
            break;
        };
        if let Some(evicted) = cache.remove(&victim) {
            total -= evicted.len();
        }
    }
    cache.insert(key.clone(), bytes);
    None
}

impl AgentView {
    // -- Image viewer input --------------------------------------------------

    /// Handle a key event in the image viewer modal.
    pub(super) fn handle_image_viewer_key(&mut self, key: &KeyEvent) -> InputOutcome {
        use crossterm::event::KeyCode;

        if self.image_viewer.is_none() {
            return InputOutcome::Unchanged;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                // Clear the Kitty image before closing.
                // Old code bypassed STDERR_OUTPUT_LOCK which could interleave mid-frame
                fuigo_shell::util::with_locked_stderr(|stderr| {
                    let clear = PostFlush::from(overlay::clear_kitty());
                    let _ = clear.write_to(stderr);
                });
                self.image_viewer = None;
                self.image_load_rx = None;
                // The viewer's decoded/re-encoded overlay image (tens of MB for screenshots/renders) just dropped
                // This is the input path, so a synchronous purge lands between interactions
                crate::memory_release::release_retained_memory("image-viewer-close");
            }
            _ => {}
        }
        InputOutcome::Changed
    }

    // -- Inline media rendering -----------------------------------------------

    /// Build Kitty/iTerm2 escape sequences for an inline media placement.
    pub(super) fn build_inline_media_escapes(
        &mut self,
        placement: &crate::scrollback::render::InlineMediaPlacement,
    ) -> Option<String> {
        use crate::prompt_images::decode_image_dimensions;

        let key = placement.info.key();
        let path = &key.path;

        // During inline video playback, transmit the current frame.
        let is_video_playing = self.inline_video.as_ref().is_some_and(|v| v.path == *path);
        if is_video_playing {
            let vid_id = self.get_or_alloc_media_id(&key);
            let video = self.inline_video.as_ref()?;
            let frame_data = &video.frames[video.current_frame];
            let (w, h) = decode_image_dimensions(frame_data)
                .unwrap_or((placement.info.width, placement.info.height));
            let transmit = crate::terminal::image::transmit_inline_image(frame_data, vid_id)?;
            let place = crate::terminal::image::place_inline_image(
                frame_data,
                w,
                h,
                placement.screen_rect,
                placement.full_rows,
                placement.top_crop_rows,
                vid_id,
                true,
            )?;
            return Some(format!("{transmit}{place}"));
        }

        // Static image or video poster frame.
        // Allocate the Kitty id only *after* bytes are in hand: a not-yet-written path (or a failed read) must return `None` without recording an id
        // The next time the path is seen, `needs_transmit` would be false and only `place` (no `transmit`) would emit, leaving a blank image
        let needs_transmit = !self.inline_media_ids.contains_key(&key);

        // Cache bytes before any id allocation
        // Place-only frames after an eviction (id kept, cache dropped) must reload or they dead-end on a permanent spinner
        let mut oversized: Option<Vec<u8>> = None;
        if !self.inline_media_cache.contains_key(&key) {
            // A missing file keeps polling cheaply (generation may still be writing it) and never reaches the decode/ffmpeg work below
            let meta = std::fs::metadata(path).ok()?;
            // A row that claimed an earlier version of a since-rewritten file shows nothing rather than the newer pixels
            let current = crate::prompt_images::FileVersion::from_metadata(&meta);
            if key.version.is_some() && key.version != current {
                return None;
            }
            // Both clocks are read right after the stat, so every write behind this stamp is
            // older than `now`: that is what lets a later verification rule out a same-tick write.
            let wall = std::time::SystemTime::now();
            let now = std::time::Instant::now();
            // A failure is retried only when the file changed since
            // A file caught mid-write self-heals; a genuinely broken one doesn't re-run decode/extraction every frame
            // No stamp (no mtime) means no change signal: never negative-cache, keep retrying
            // While the metadata cannot tell those apart, the digest does (`FailedMediaLoad`)
            let stamp = MediaFileStamp::from_metadata(&meta);
            if let Some(stamp) = stamp
                && let Some(failed) = self.inline_media_load_failed.get_mut(&key)
                && failed.still_matches(&stamp, now, || media_file_digest(path))
            {
                return None;
            }
            // The digest is taken from the bytes this attempt itself used, never re-read after the
            // attempt: a second read could pick up the very rewrite the next frame has to notice,
            // and would then file the new contents under the old failure.
            let (loaded, digest) = if placement.info.is_video {
                // ffmpeg reads the file itself, so the digest costs one read here — against a
                // process spawn and a decode, which is what it saves on the frames after this one.
                // It is read only when the stamp could hide a rewrite (`FailedMediaLoad::record`
                // would not consult it otherwise) and only up to `MEDIA_DIGEST_MAX_BYTES`. A video
                // still being written moves its stamp on every frame, so every frame is a fresh
                // attempt — ffmpeg on each, as before this cache — plus this one bounded read.
                let digest = stamp
                    .is_some_and(|stamp| stamp.may_hide_a_rewrite(wall))
                    .then(|| media_file_digest(path))
                    .flatten();
                let loaded = crate::prompt_images::extract_poster_frame(path).and_then(
                    |(frame_bytes, _, _)| {
                        crate::terminal::image::prepare_overlay_image_bytes(&frame_bytes)
                    },
                );
                (loaded, digest)
            } else {
                // A local preview was checked against the allowed folders when claimed: a swapped folder is not read
                let raw = crate::prompt_images::local_preview_path_unchanged(path)
                    .then(|| read_inline_image_capped(path, &meta))
                    .flatten();
                let loaded = raw
                    .as_deref()
                    .and_then(crate::terminal::image::prepare_overlay_image_bytes);
                (loaded, raw.as_deref().and_then(media_digest_of_bytes))
            };
            let Some(bytes) = loaded else {
                match stamp {
                    Some(stamp) => {
                        self.inline_media_load_failed.insert(
                            key.clone(),
                            FailedMediaLoad::record(stamp, digest, wall, now),
                        );
                    }
                    None => {
                        self.inline_media_load_failed.remove(&key);
                    }
                }
                return None;
            };
            self.inline_media_load_failed.remove(&key);
            // Bound the cache: a long image-heavy session must not pin every encoded image for its lifetime
            // Evicting drops only CPU-side bytes; Kitty placements already transmitted stay valid on the GPU (`inline_media_ids` is kept)
            // An evicted key re-reads from disk if it needs a re-transmit
            oversized = cache_inline_media_bytes(
                &mut self.inline_media_cache,
                &key,
                bytes,
                INLINE_MEDIA_CACHE_MAX_BYTES,
            );
        }
        // Every failure above returned `None` before this, preserving the no-id-without-bytes invariant
        let image_id = self.get_or_alloc_media_id(&key);
        let image_data: &[u8] = match &oversized {
            Some(bytes) => bytes,
            None => self.inline_media_cache.get(&key)?,
        };
        let mut transmit_esc = String::new();
        if needs_transmit {
            transmit_esc = crate::terminal::image::transmit_inline_image(image_data, image_id)?;
        }
        let (w, h) = decode_image_dimensions(image_data)
            .unwrap_or((placement.info.width, placement.info.height));

        // iTerm2 has no place-only escape; re-emit when placement moves
        let emit_iterm = self
            .inline_media_iterm_emitted
            .get(&key)
            .is_none_or(|last| *last != placement.screen_rect);
        let place_esc = crate::terminal::image::place_inline_image(
            image_data,
            w,
            h,
            placement.screen_rect,
            placement.full_rows,
            placement.top_crop_rows,
            image_id,
            emit_iterm,
        )?;
        if emit_iterm
            && crate::terminal::image::detect_graphics_protocol()
                == crate::terminal::image::GraphicsProtocol::ITerm2
        {
            self.inline_media_iterm_emitted
                .insert(key, placement.screen_rect);
        }

        Some(format!("{transmit_esc}{place_esc}"))
    }

    /// Draw the thin rounded frame around a picture and register its click area (frame included, visible part only).
    /// The frame is drawn from the picture's full geometry, so a half scrolled-off picture shows only the frame rows still on screen.
    pub(super) fn paint_media_frame(
        &mut self,
        buf: &mut Buffer,
        placement: &crate::scrollback::render::InlineMediaPlacement,
        theme: &Theme,
    ) {
        use ratatui::layout::Position;
        let pane_top = self.pane_areas.scrollback.y;
        let sb = self.last_scrollback_selection_model.content_area;
        let rect = placement.screen_rect;
        let top = i32::from(rect.y) - i32::from(placement.top_crop_rows) - 1;
        let bottom = top + i32::from(placement.full_rows) + 1;
        let (left, right) = (rect.x.saturating_sub(1), rect.x + rect.width);
        let (hx, hy) = self.last_mouse_pos;
        let hovered = i32::from(hy) >= top
            && i32::from(hy) <= bottom
            && hx >= left
            && hx <= right
            && sb.contains(Position::new(hx, hy));
        let style = Style::default().fg(if hovered { theme.gray } else { theme.gray_dim });
        let bar = "\u{2500}".repeat(usize::from(rect.width));
        for y in top.max(i32::from(sb.y))..=bottom.min(i32::from(sb.y + sb.height) - 1) {
            let (l, r, mid) = if y == top {
                ("\u{256d}", "\u{256e}", bar.as_str())
            } else if y == bottom {
                ("\u{2570}", "\u{256f}", bar.as_str())
            } else {
                ("\u{2502}", "\u{2502}", "")
            };
            let y = y as u16;
            buf.set_string_safe(left, y, l, style);
            if !mid.is_empty() {
                buf.set_string_safe(rect.x, y, mid, style);
            }
            buf.set_string_safe(right, y, r, style);
        }
        let visible_top = top.max(i32::from(sb.y));
        let visible_bottom = bottom.min(i32::from(sb.y + sb.height) - 1);
        if visible_top <= visible_bottom {
            self.inline_media_hits.media_areas.push((
                ratatui::layout::Rect::new(
                    left,
                    visible_top as u16,
                    rect.width + 2,
                    (visible_bottom - visible_top + 1) as u16,
                ),
                placement.info.path.clone(),
                placement.entry_id,
                top - i32::from(pane_top),
            ));
        }
    }

    /// Paint each visible Mermaid affordance row (`◇ mermaid [Open Image] [Copy Image Path] [Copy Source]`) and register its click hit-rects.
    ///
    /// The leading `◇ mermaid` label is a dim, non-clickable marker.
    /// Every button is always clickable (`[Open]`/`[Copy path]` render lazily on click).
    /// A button whose hit-rect is under the mouse is highlighted, the rest are dim.
    /// A trailing dim `rendering…` hint follows the buttons while an on-click render for that diagram is in flight.
    /// The whole layout (label, button, and hint columns) comes from [`affordance_row`](crate::scrollback::blocks::mermaid_content::affordance_row).
    /// The painted labels and the hit-rects therefore can't drift.
    /// Each segment is clipped to `screen_rect.width` (which excludes the timestamp reserve).
    pub(super) fn paint_diagram_affordances(
        &mut self,
        buf: &mut Buffer,
        placements: Vec<crate::scrollback::render::DiagramAffordancePlacement>,
        theme: &Theme,
    ) {
        use crate::scrollback::blocks::mermaid_content::affordance_row;
        use ratatui::style::Modifier;
        use unicode_width::UnicodeWidthStr;

        let (hover_col, hover_row) = self.last_mouse_pos;
        for aff in placements {
            let crate::scrollback::render::DiagramAffordancePlacement {
                screen_rect: rect,
                source,
                copy,
            } = aff;
            if let Some(copy) = copy {
                self.paint_copy_row(buf, rect, &copy, theme);
                continue;
            }
            // The transient `rendering…` hint shows only while an on-click render for this diagram is in flight
            let rendering = self.diagram_is_rendering(&source);
            let row = affordance_row(rendering);
            // A segment is drawn only if it fits wholly within the row width (which already excludes the timestamp reserve)
            // Labels never spill past the content area and hit-rects stay inside the row
            let fits =
                |col: u16, label: &str| col + UnicodeWidthStr::width(label) as u16 <= rect.width;

            // Leading dim, non-clickable `◇ mermaid` label.
            let (label_col, label_text) = row.label;
            if fits(label_col, label_text) {
                buf.set_string_safe(
                    rect.x.saturating_add(label_col),
                    rect.y,
                    label_text,
                    Style::default().fg(theme.gray_dim),
                );
            }

            // Register the diagram's source once (moved, not cloned; the placement is owned and used only here) when at least one button fits
            // Every fitting button below indexes into it for click routing
            let source_idx = if row.buttons.iter().any(|b| fits(b.col, b.label)) {
                let idx = self.inline_media_hits.mermaid_sources.len();
                self.inline_media_hits.mermaid_sources.push(source);
                Some(idx)
            } else {
                None
            };
            for btn in row.buttons {
                if !fits(btn.col, btn.label) {
                    continue;
                }
                let bx = rect.x.saturating_add(btn.col);
                let width = UnicodeWidthStr::width(btn.label) as u16;
                let hit = Rect {
                    x: bx,
                    y: rect.y,
                    width,
                    height: 1,
                };
                // Hovered button is highlighted; idle buttons stay at the normal `gray`
                // Normal `gray` is brighter than the dim `◇ mermaid` label, so the buttons remain discoverable at rest
                let style = if hit.contains((hover_col, hover_row).into()) {
                    Style::default()
                        .fg(theme.text_primary)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    Style::default().fg(theme.gray)
                };
                buf.set_string_safe(bx, rect.y, btn.label, style);
                if let Some(idx) = source_idx {
                    self.inline_media_hits
                        .mermaid_buttons
                        .push((hit, btn.kind, idx));
                }
            }

            // Trailing dim `rendering…` hint after the buttons (not clickable).
            if let Some((col, status)) = row.status
                && fits(col, status)
            {
                buf.set_string_safe(
                    rect.x.saturating_add(col),
                    rect.y,
                    status,
                    Style::default().fg(theme.gray_dim),
                );
            }
        }
    }

    /// Paint a `[Copy]` row under a code block or table and register its click hit-rects.
    ///
    /// The leading label (language, file name or `table`) is dim and inert; each button is clickable and, like the Mermaid buttons,
    /// highlights under the mouse.
    /// A click copies the text registered for that button (kept verbatim, tabs included).
    /// A segment is drawn only if it fits wholly within the row width.
    fn paint_copy_row(
        &mut self,
        buf: &mut Buffer,
        rect: ratatui::layout::Rect,
        copy: &crate::scrollback::blocks::mermaid_content::CopyRow,
        theme: &Theme,
    ) {
        use crate::scrollback::blocks::mermaid_content::{AffordanceKind, copy_row_button_cols};
        use ratatui::style::Modifier;
        use unicode_width::UnicodeWidthStr;

        let (hover_col, hover_row) = self.last_mouse_pos;
        let fits = |col: u16, label: &str| col + UnicodeWidthStr::width(label) as u16 <= rect.width;
        if fits(0, &copy.label) {
            buf.set_string_safe(
                rect.x,
                rect.y,
                &copy.label,
                Style::default().fg(theme.gray_dim),
            );
        }
        for (button, col) in copy.buttons.iter().zip(copy_row_button_cols(copy)) {
            if !fits(col, &button.label) {
                continue;
            }
            let bx = rect.x.saturating_add(col);
            let hit = Rect {
                x: bx,
                y: rect.y,
                width: UnicodeWidthStr::width(button.label.as_str()) as u16,
                height: 1,
            };
            let style = if hit.contains((hover_col, hover_row).into()) {
                Style::default()
                    .fg(theme.text_primary)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                Style::default().fg(theme.gray)
            };
            buf.set_string_safe(bx, rect.y, &button.label, style);
            let idx = self.inline_media_hits.mermaid_sources.len();
            self.inline_media_hits
                .mermaid_sources
                .push(button.text.clone());
            let kind = if button.label == crate::scrollback::blocks::copy_rows::COPY_AS_TSV {
                AffordanceKind::CopyHtml
            } else {
                AffordanceKind::CopyText
            };
            self.inline_media_hits
                .mermaid_buttons
                .push((hit, kind, idx));
        }
    }

    /// Whether the diagram with `source` has an on-click render in flight (drives the affordance row's transient `rendering…` hint).
    fn diagram_is_rendering(&self, source: &str) -> bool {
        self.mermaid_is_rendering(source)
    }

    /// Get or allocate a Kitty image ID for the given media key.
    fn get_or_alloc_media_id(&mut self, key: &crate::prompt_images::MediaKey) -> u32 {
        if let Some(&id) = self.inline_media_ids.get(key) {
            return id;
        }
        let id = self.next_inline_media_id;
        self.next_inline_media_id += 1;
        self.inline_media_ids.insert(key.clone(), id);
        id
    }

    /// Drain this agent's inline-media placement tracking and return the Kitty delete escapes for every image it has placed on the GPU.
    ///
    /// Kitty graphics are independent of the cell grid: they survive redraws until explicitly deleted.
    /// Every regular clear path lives inside [`AgentView::draw`].
    /// When another view takes over the frame (e.g. the agent dashboard), those per-frame clears stop running.
    /// The caller then uses this to delete whatever this agent left on screen.
    /// Resetting `inline_media_ids` forces a fresh transmit when this agent next draws.
    /// Any active inline playback is stopped, mirroring the scrolled-off-screen clear path.
    ///
    /// Returns `None` when this agent (and its subagent views) has no placements.
    pub(crate) fn take_inline_media_clear_escapes(&mut self) -> Option<String> {
        let mut clear_esc = self
            .take_own_inline_media_clear_escapes()
            .unwrap_or_default();
        if let Some(esc) = self.take_subagent_inline_media_clear_escapes() {
            clear_esc.push_str(&esc);
        }
        (!clear_esc.is_empty()).then_some(clear_esc)
    }

    /// This view's own placements only, leaving `subagent_views` untouched.
    /// The fullscreen-subagent takeover in [`AgentView::draw`] uses it.
    /// The parent's images must be deleted, but the child is about to draw and manages its own placements.
    /// Draining it too would just force a re-transmit.
    pub(super) fn take_own_inline_media_clear_escapes(&mut self) -> Option<String> {
        // Also proceed when only playback state remains (`inline_video` Some with no active placements)
        // That happens when frames finish loading after the media scrolled off
        // The drain must still stop the ticking video, or it keeps holding the animation gate open invisibly and its eventual drop is never purged
        if !self.inline_media_active
            && self.inline_media_ids.is_empty()
            && self.inline_video.is_none()
        {
            return None;
        }
        self.inline_media_active = false;
        self.stop_inline_playback();
        let mut clear_esc = String::new();
        for &id in self.inline_media_ids.values() {
            clear_esc.push_str(&crate::terminal::image::clear_kitty_image(id));
        }
        self.inline_media_ids.clear();
        self.inline_media_iterm_emitted.clear();
        self.last_placed_ids.clear();
        (!clear_esc.is_empty()).then_some(clear_esc)
    }

    /// Forget which Kitty images the terminal holds, so the next frame re-transmits them instead of placing ids that no longer exist.
    /// Call after a full screen clear: Ghostty drops image data on `ESC[2J`, and a place-only frame with `q=2` then fails silently and draws nothing.
    pub(crate) fn forget_transmitted_inline_media(&mut self) {
        self.inline_media_ids.clear();
        self.inline_media_iterm_emitted.clear();
        self.last_placed_ids.clear();
        for child in self.subagent_views.values_mut() {
            child.forget_transmitted_inline_media();
        }
    }

    /// Stop inline video playback, dropping the pre-extracted frame set (~50-300 MB), and request a post-draw purge for it.
    /// Returns whether a video was actually playing.
    /// Draw-path callers rely on the deferred request (never a synchronous mid-frame purge); image-only paths must not purge at all.
    pub(super) fn stop_inline_playback(&mut self) -> bool {
        let had_video = self.inline_video.take().is_some();
        if had_video {
            crate::memory_release::request_release_after_draw("inline-video-stop");
        }
        had_video
    }

    /// Install freshly-extracted inline video frames, dropping (and requesting a post-draw purge for) any previous playback's frame set.
    /// The tick path calls this when the background extraction completes.
    pub(crate) fn replace_inline_video(&mut self, video: crate::app::agent_view::InlineVideoState) {
        if self.inline_video.replace(video).is_some() {
            // Switching videos: the previous frame set just dropped.
            crate::memory_release::request_release_after_draw("inline-video-replace");
        }
    }

    /// Subagent fullscreen views render inline media with their own ids; drain those (recursively), leaving this view's placements alone.
    pub(super) fn take_subagent_inline_media_clear_escapes(&mut self) -> Option<String> {
        let mut clear_esc = String::new();
        for child in self.subagent_views.values_mut() {
            if let Some(esc) = child.take_inline_media_clear_escapes() {
                clear_esc.push_str(&esc);
            }
        }
        (!clear_esc.is_empty()).then_some(clear_esc)
    }

    /// Refresh [`Self::media_link_paths`] (the absolute paths of media generated in this transcript) from scrollback.
    /// The refresh runs only when the scrollback generation has changed.
    /// The model prints short session-relative paths (`images/1.jpg`).
    /// Resolving them against the actual generated files ties each link to the file its message produced (correct across forks).
    /// It never opens an out-of-session or arbitrary file.
    pub(crate) fn ensure_media_link_paths(&mut self) {
        let generation = self.scrollback.generation();
        if self.media_link_paths_gen == Some(generation) {
            return;
        }
        self.media_link_paths_gen = Some(generation);
        self.media_link_paths.clear();
        self.media_link_paths.extend(
            self.scrollback
                .iter_entries()
                .filter_map(|(_, entry)| entry.block.media_ref_path()),
        );
    }

    /// Open a media file in the OS-native default application (Preview, default video player, etc.).
    /// The `[Open]` button, the inline-image click target, and the Enter-key handler all route here.
    pub(crate) fn open_media_natively(&mut self, path: &std::path::Path) -> bool {
        if crate::app::link_opener::open_path(path) {
            self.show_toast("Opening in default app\u{2026}");
            true
        } else {
            self.show_toast("Could not open file");
            false
        }
    }

    /// Whether a video can play inside the terminal: it needs a graphics protocol to draw frames and ffmpeg to extract them.
    pub(crate) fn inline_video_playback_available() -> bool {
        crate::terminal::image::detect_graphics_protocol().supports_images()
            && crate::inline_media_ffmpeg::ffmpeg_available()
    }

    /// Start or restart inline video playback.
    /// If already playing for this path, playback restarts from the beginning.
    /// Frames are extracted via ffmpeg in a background thread so the UI never blocks.
    ///
    /// When the terminal cannot draw frames or ffmpeg is missing there is nothing to extract, so the file opens in the system's default
    /// player straight away (no "Loading video" toast, no extraction thread, no dead end).
    pub(crate) fn start_inline_video_playback(&mut self, path: &std::path::Path) {
        if !Self::inline_video_playback_available() {
            self.open_media_natively(path);
            return;
        }
        // If already loaded for this path, restart
        if let Some(ref mut video) = self.inline_video
            && video.path == path
        {
            video.current_frame = 0;
            video.finished = false;
            video.last_frame_time = std::time::Instant::now();
            return;
        }
        // Extract frames in a background thread to avoid blocking the UI.
        let path_owned = path.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        self.video_load_rx = Some(rx);
        self.show_toast("Loading video\u{2026}");
        std::thread::spawn(move || {
            let result =
                crate::prompt_images::VideoViewerState::open_from_path(&path_owned).map(|viewer| {
                    InlineVideoState {
                        path: path_owned,
                        frames: viewer.frames,
                        current_frame: 0,
                        last_frame_time: std::time::Instant::now(),
                        fps: viewer.fps,
                        finished: false,
                    }
                });
            let _ = tx.send(result);
        });
    }

    // -- Inline media click handling -----------------------------------------

    /// Handle a click on inline media buttons.
    /// Returns `Some(InputOutcome)` if the click was consumed, `None` to fall through to normal handling.
    pub(in crate::app) fn handle_inline_media_click(
        &mut self,
        col: u16,
        row: u16,
    ) -> Option<InputOutcome> {
        let pos = ratatui::layout::Position::new(col, row);

        // [Open] button: open natively. Checked before the play targets so a video's [Open] button opens rather than plays.
        let open_target = self
            .inline_media_hits
            .open_buttons
            .iter()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, path)| path.clone());
        if let Some(path) = open_target {
            self.open_media_natively(&path);
            return Some(InputOutcome::Changed);
        }

        // A picture or its frame: that picture grows in place, or shrinks back
        let picture = self
            .inline_media_hits
            .media_areas
            .iter()
            .find(|(rect, ..)| rect.contains(pos))
            .map(|(_, path, id, top)| (path.clone(), *id, *top));
        if let Some((path, id, top)) = picture {
            // Frame (2), button row (1) and padding (1) come off the visible transcript height; never below a small picture
            let cap = self
                .last_scrollback_selection_model
                .content_area
                .height
                .saturating_sub(4)
                .max(crate::inline_media_ffmpeg::THUMBNAIL_MAX_ROWS);
            self.scrollback.toggle_media_expanded(id, &path, cap, top);
            return Some(InputOutcome::Changed);
        }

        // [Play] button or video poster: start/restart inline playback
        let play_target = self
            .inline_media_hits
            .play_buttons
            .iter()
            .chain(self.inline_media_hits.video_play_areas.iter())
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, path)| path.clone());
        if let Some(path) = play_target {
            self.start_inline_video_playback(&path);
            return Some(InputOutcome::Changed);
        }

        // [Copy] button: copy image to clipboard (async)
        if let Some((_, path)) = self
            .inline_media_hits
            .copy_image_buttons
            .iter()
            .find(|(rect, _)| rect.contains(pos))
        {
            let path = path.clone();
            std::thread::spawn(move || {
                if let Err(e) = fuigo_shell::util::clipboard::set_image_file(&path) {
                    tracing::debug!("copy image failed: {e}");
                }
            });
            self.show_toast("Copied image");
            return Some(InputOutcome::Changed);
        }

        // Click on filepath line: copy path to clipboard
        if let Some((_, path)) = self
            .inline_media_hits
            .filepath_areas
            .iter()
            .find(|(rect, _)| rect.contains(pos))
        {
            let path_str = path.display().to_string();
            self.copy_to_clipboard(&path_str);
            return Some(InputOutcome::Changed);
        }

        // Mermaid affordance row: render-on-click (Open/Copy path) or copy source
        // Resolve the kind and source index first so the `mermaid_buttons` borrow ends before the `&mut self` dispatch below
        let mermaid_hit = self
            .inline_media_hits
            .mermaid_buttons
            .iter()
            .find(|(rect, _, _)| rect.contains(pos))
            .map(|&(_, kind, idx)| (kind, idx));
        if let Some((kind, idx)) = mermaid_hit {
            let source = self
                .inline_media_hits
                .mermaid_sources
                .get(idx)
                .cloned()
                .unwrap_or_default();
            self.on_mermaid_affordance_click(kind, source);
            return Some(InputOutcome::Changed);
        }

        None
    }

    /// Route a Mermaid affordance-row click.
    /// `[Copy source]` copies the diagram source (no render).
    /// `[Open]`/`[Copy path]` render it lazily at the live theme/width and then open the PNG / copy its path.
    /// `source` is moved into the renderer, never cloned. `copy_to_clipboard` owns the copy toast.
    fn on_mermaid_affordance_click(
        &mut self,
        kind: crate::scrollback::blocks::mermaid_content::AffordanceKind,
        source: String,
    ) {
        use crate::scrollback::blocks::mermaid_content::AffordanceKind;
        match kind {
            AffordanceKind::CopySource | AffordanceKind::CopyText => {
                if !self.copy_to_clipboard(&source).success() {
                    crate::unified_log::error(
                        "mermaid.copy_source.failed",
                        self.session.session_id.as_ref().map(|s| s.0.as_ref()),
                        Some(serde_json::json!({ "source_len": source.len() })),
                    );
                }
            }
            AffordanceKind::CopyHtml => {
                // The TSV keeps one row per line and one cell per tab (copy_rows strips both from cells)
                let rows: Vec<Vec<String>> = source
                    .split('\n')
                    .map(|row| row.split('\t').map(str::to_owned).collect())
                    .collect();
                let html = fuigo_pager_render::clipboard::table_html(&rows);
                let delivery = fuigo_pager_render::clipboard::try_set_html(&html, &source);
                self.show_toast_ticks(delivery.toast_message().as_ref(), delivery.toast_ticks());
            }
            AffordanceKind::Open | AffordanceKind::CopyPath => {
                let action = if matches!(kind, AffordanceKind::Open) {
                    crate::app::mermaid_worker::MermaidClickAction::Open
                } else {
                    crate::app::mermaid_worker::MermaidClickAction::CopyPath
                };
                self.request_mermaid_render(source, action);
            }
        }
    }

    // -- Video viewer input --------------------------------------------------

    /// Handle a key event in the video viewer modal.
    pub(super) fn handle_video_viewer_key(&mut self, key: &KeyEvent) -> InputOutcome {
        use crossterm::event::KeyCode;

        let Some(ref mut viewer) = self.video_viewer else {
            return InputOutcome::Unchanged;
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                // Clear the Kitty image before closing.
                fuigo_shell::util::with_locked_stderr(|stderr| {
                    let clear = PostFlush::from(overlay::clear_kitty());
                    let _ = clear.write_to(stderr);
                });
                self.video_viewer = None;
                // The viewer's pre-extracted frame set (~50-300 MB for a typical clip) just dropped; return the pages to the OS
                crate::memory_release::release_retained_memory("video-viewer-close");
            }
            KeyCode::Char(' ') => {
                viewer.toggle_play_pause();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                viewer.seek_forward();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                viewer.seek_backward();
            }
            _ => {}
        }
        InputOutcome::Changed
    }

    // -- /gboom easter egg input ------------------------------------------------

    /// Handle a key event in the `/gboom` game modal.
    pub(super) fn handle_gboom_key(&mut self, key: &KeyEvent) -> InputOutcome {
        let Some(ref mut gboom) = self.gboom else {
            return InputOutcome::Unchanged;
        };
        match gboom.handle_key(key) {
            crate::gboom::GboomKeyOutcome::Close => {
                // Clear the kitty image before closing (same as the video viewer) so no stale frame lingers in the cell grid
                fuigo_shell::util::with_locked_stderr(|stderr| {
                    let clear = PostFlush::from(overlay::clear_kitty());
                    let _ = clear.write_to(stderr);
                });
                self.gboom = None;
            }
            crate::gboom::GboomKeyOutcome::Changed => {}
        }
        InputOutcome::Changed
    }

    /// Handle a key-release in the `/gboom` modal (un-latch movement).
    pub(super) fn handle_gboom_release(&mut self, key: &KeyEvent) -> InputOutcome {
        if let Some(ref mut gboom) = self.gboom {
            gboom.handle_release(key);
        }
        InputOutcome::Changed
    }

    pub(super) fn handle_gboom_mouse(&mut self, mouse: &MouseEvent) -> InputOutcome {
        if let Some(ref mut gboom) = self.gboom {
            gboom.handle_mouse(mouse);
        }
        InputOutcome::Changed
    }
}

#[cfg(test)]
mod tests {
    use crate::memory_release::test_support;

    fn make_agent() -> crate::app::agent_view::AgentView {
        crate::test_util::make_agent_view(None, "/tmp")
    }

    fn stub_inline_video() -> crate::app::agent_view::InlineVideoState {
        crate::app::agent_view::InlineVideoState {
            path: std::path::PathBuf::from("/tmp/clip.mp4"),
            frames: vec![Vec::new()],
            current_frame: 0,
            last_frame_time: std::time::Instant::now(),
            fps: 1.0,
            finished: false,
        }
    }

    /// W-TUI-97: the table's existing block copy (`[Copy as TSV]`) sets an HTML table of escaped cell text through
    /// `try_set_html`, with the TSV as the plain flavour; a cell's markup or link never becomes a tag.
    #[test]
    fn w_tui_97_table_block_copy_sets_escaped_html_and_text() {
        use crate::scrollback::blocks::markdown_content::MarkdownContent;
        use crate::scrollback::blocks::mermaid_content::copy_row_button_cols;
        use crate::scrollback::render::DiagramAffordancePlacement;
        use fuigo_pager_render::clipboard::test_support::{capture_html_copies, take_html_copies};
        let _theme = crate::theme::cache::pin_theme();
        let content = MarkdownContent::new(
            "| name | note |\n| --- | --- |\n| a < b & \"c\" | [t](https://x.example) |\n",
        );
        let (_, copy) = content
            .copy_row_specs()
            .into_iter()
            .next()
            .expect("the table has a copy row");
        let button = copy
            .buttons
            .iter()
            .position(|b| b.label == "[Copy as TSV]")
            .expect("a [Copy as TSV] button");
        let button_count = copy.buttons.len();
        let tsv = copy.buttons[button].text.clone();
        let col = copy_row_button_cols(&copy)[button];
        let mut agent = make_agent();
        let rect = ratatui::layout::Rect::new(0, 0, 120, 1);
        let mut buf = ratatui::buffer::Buffer::empty(rect);
        agent.paint_diagram_affordances(
            &mut buf,
            vec![DiagramAffordancePlacement {
                screen_rect: rect,
                source: String::new(),
                copy: Some(copy),
            }],
            &crate::theme::Theme::current(),
        );
        capture_html_copies();
        let _ = agent.handle_inline_media_click(col, 0);
        let copies = take_html_copies();
        assert_eq!(copies.len(), 1, "one HTML copy");
        let (html, text) = &copies[0];
        assert_eq!(text, &tsv, "the plain flavour is the TSV");
        assert!(
            html.contains("<td>a &lt; b &amp; &quot;c&quot;</td><td>t</td>"),
            "html = {html}"
        );
        assert!(
            html.starts_with("<table><tr><th>name</th>"),
            "html = {html}"
        );
        assert!(
            !html.contains("<a") && !html.contains("href"),
            "html = {html}"
        );
        assert_eq!(button_count, 2, "no third [Copy as HTML] button");
    }

    // -- Negative-cache identity ---------------------------------------------

    use super::{
        COARSE_TIMESTAMP_WINDOW, FailedMediaLoad, FailureProof, MEDIA_DIGEST_MAX_BYTES,
        MediaFileStamp, media_bytes_digest, media_digest_of_bytes, media_file_digest,
    };
    use std::time::{Duration, Instant, SystemTime};

    /// A metadata stamp for a file last touched at `touched`, as `from_metadata` would report it.
    fn stamp_touched_at(touched: SystemTime) -> MediaFileStamp {
        #[cfg(unix)]
        let ctime = {
            let d = touched
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("test stamps sit after the epoch");
            (d.as_secs() as i64, i64::from(d.subsec_nanos()))
        };
        MediaFileStamp {
            len: 4096,
            modified: touched,
            #[cfg(unix)]
            ino: 4_242,
            #[cfg(unix)]
            ctime,
        }
    }

    /// A failed attempt at `(wall, t0)` on a file whose stamp is `stamp`, recording `bytes`.
    fn failed_at(
        stamp: MediaFileStamp,
        bytes: &[u8],
        wall: SystemTime,
        t0: Instant,
    ) -> FailedMediaLoad {
        FailedMediaLoad::record(stamp, Some(media_bytes_digest(bytes)), wall, t0)
    }

    /// The shape of the bug this cache had: a same-length in-place rewrite that lands on the same
    /// coarse clock tick as the failed write leaves `len`, mtime, inode and ctime all identical, so
    /// the metadata stamp says "unchanged" about a file whose contents are completely different.
    /// Pinned here with the stamps forced equal, so it holds at any speed and on any filesystem.
    #[test]
    fn a_same_tick_same_length_rewrite_is_not_proven_unchanged() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut failed = failed_at(stamp, b"half-written placeholder", wall, t0);
        assert!(
            !failed.still_matches(&stamp, t0, || Some(media_bytes_digest(b"the real png"))),
            "identical metadata must not outvote different contents inside the coarse-tick window"
        );
    }

    /// The other half: same tick, same bytes, so the file really is the one that failed and another
    /// frame must not pay for the decode again.
    #[test]
    fn a_same_tick_reread_of_the_same_bytes_stays_cached() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut failed = failed_at(stamp, b"still broken", wall, t0);
        assert!(failed.still_matches(&stamp, t0, || Some(media_bytes_digest(b"still broken"))));
    }

    /// The draw loop idles once the session is quiet (`AppView::tick_demand` -> `TickDemand::None`), so
    /// the frame after a same-tick rewrite may come minutes later. It must still notice the rewrite:
    /// the file's own timestamps cannot say whether that rewrite happened, however old they are.
    #[test]
    fn a_same_tick_rewrite_first_seen_after_the_window_is_still_detected() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut failed = failed_at(stamp, b"half-written placeholder", wall, t0);
        let later = t0 + COARSE_TIMESTAMP_WINDOW + Duration::from_secs(1);
        assert!(
            !failed.still_matches(&stamp, later, || Some(media_bytes_digest(b"the real png"))),
            "a same-tick rewrite must be noticed by the next drawn frame, however late it is drawn"
        );
    }

    /// A frame that verifies the bytes a full window after the attempt settles the entry: no write
    /// after that read can share the attempt's tick, so the stamp is proof and the file is never
    /// read again. A verification inside the window settles nothing — the next same-tick write
    /// could still be ahead of it.
    #[test]
    fn a_verification_a_full_window_after_the_attempt_settles_the_entry() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut failed = failed_at(stamp, b"still broken", wall, t0);
        let inside = t0 + COARSE_TIMESTAMP_WINDOW - Duration::from_millis(1);
        assert!(failed.still_matches(&stamp, inside, || Some(media_bytes_digest(b"still broken"))));
        assert!(
            matches!(failed.proof, FailureProof::Contents { .. }),
            "a verification inside the window must not settle the entry"
        );
        let at_window = t0 + COARSE_TIMESTAMP_WINDOW;
        assert!(failed.still_matches(&stamp, at_window, || {
            Some(media_bytes_digest(b"still broken"))
        }));
        assert_eq!(failed.proof, FailureProof::Stamp);
        assert!(
            failed.still_matches(&stamp, at_window + Duration::from_secs(3600), || {
                panic!("a settled entry must not read the file again")
            })
        );
    }

    /// Once the file was already older than the window when the attempt saw it, a later write
    /// cannot share its tick, so the metadata is proof on its own and the file is never read again.
    #[test]
    fn a_settled_file_is_trusted_without_reading_it() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall - COARSE_TIMESTAMP_WINDOW);
        let mut failed = failed_at(stamp, b"still broken", wall, t0);
        assert_eq!(failed.proof, FailureProof::Stamp);
        assert!(failed.still_matches(&stamp, t0, || {
            panic!("a settled file must not be re-read to decide the negative cache")
        }));
    }

    /// A timestamp from the future means the clocks disagree and nothing about the metadata can be
    /// reasoned about, so the contents decide there too.
    #[test]
    fn a_timestamp_in_the_future_falls_back_to_the_contents() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall + Duration::from_secs(3600));
        let mut failed = failed_at(stamp, b"half-written placeholder", wall, t0);
        assert!(!failed.still_matches(&stamp, t0, || Some(media_bytes_digest(b"the real png"))));
    }

    /// A broken file whose timestamp sits in the future never settles by its own clock. It must
    /// settle by the checker's: once a frame has verified the bytes a full window after the attempt,
    /// no later write can leave the stamp untouched, and the file is never read again.
    #[test]
    fn a_broken_file_with_a_future_timestamp_settles_on_the_checkers_clock() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall + Duration::from_secs(3600));
        let mut failed = failed_at(stamp, b"still broken", wall, t0);
        let verified_at = t0 + COARSE_TIMESTAMP_WINDOW;
        assert!(failed.still_matches(&stamp, verified_at, || {
            Some(media_bytes_digest(b"still broken"))
        }));
        let after = verified_at + Duration::from_secs(1);
        assert!(failed.still_matches(&stamp, after, || {
            panic!("a file verified a full window after the attempt must not be read again")
        }));
    }

    /// Nothing is proven by a file that cannot be read at check time: it is retried, and the
    /// attempt records what it finds.
    #[test]
    fn an_unreadable_file_at_check_time_retries() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut failed = failed_at(stamp, b"still broken", wall, t0);
        assert!(!failed.still_matches(&stamp, t0, || None));
    }

    /// A failure recorded without a digest — the attempt could not read the file, or the file is
    /// above the digest cap — has nothing content-based to verify, ever. Its stamp decides on its
    /// own from the start: no per-frame read, no per-frame retry, and (for a file above the cap)
    /// the same-tick same-length rewrite goes undetected until some metadata moves.
    #[test]
    fn a_failure_recorded_without_a_digest_is_decided_by_its_stamp_alone() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let stamp = stamp_touched_at(wall);
        let mut never_read = FailedMediaLoad::record(stamp, None, wall, t0);
        assert_eq!(never_read.proof, FailureProof::Stamp);
        assert!(never_read.still_matches(&stamp, t0, || {
            panic!("there is nothing to compare a read against")
        }));
        let moved = stamp_touched_at(wall + Duration::from_secs(1));
        assert!(!never_read.still_matches(&moved, t0, || {
            panic!("a changed stamp is already an answer")
        }));
    }

    /// The cheap half still short-circuits: a moved stamp is a change, and no read is needed to say so.
    #[test]
    fn a_moved_metadata_stamp_needs_no_read() {
        let (wall, t0) = (SystemTime::now(), Instant::now());
        let mut failed = failed_at(
            stamp_touched_at(wall - Duration::from_secs(1)),
            b"still broken",
            wall,
            t0,
        );
        let current = stamp_touched_at(wall);
        assert!(!failed.still_matches(&current, t0, || {
            panic!("a changed stamp is already an answer")
        }));
    }

    /// A file above the digest cap is never read for its digest: the read would be the unbounded
    /// per-frame cost, so the cap answers `None` after one `fstat`.
    #[test]
    fn media_file_digest_skips_a_file_above_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.mkv");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MEDIA_DIGEST_MAX_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(media_file_digest(&path), None);
    }

    /// At the cap the file is still digested: the cap bounds the read, it does not shrink it.
    #[test]
    fn media_file_digest_reads_a_file_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("at-cap.mkv");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MEDIA_DIGEST_MAX_BYTES).unwrap();
        drop(file);
        assert!(media_file_digest(&path).is_some());
    }

    /// The image path already holds the bytes; hashing them keeps the same bound as reading them,
    /// so an image above the cap is recorded without a digest exactly like a video above it.
    #[test]
    fn media_digest_of_bytes_keeps_the_same_cap() {
        let at_cap = vec![0u8; MEDIA_DIGEST_MAX_BYTES as usize];
        assert!(media_digest_of_bytes(&at_cap).is_some());
        let above = vec![0u8; MEDIA_DIGEST_MAX_BYTES as usize + 1];
        assert_eq!(media_digest_of_bytes(&above), None);
    }

    /// Closing the video viewer modal drops the pre-extracted frame set; the purge must fire on close and never on other viewer keys.
    #[test]
    fn video_viewer_close_releases_retained_memory() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        test_support::install_counting_hook();

        let mut agent = make_agent();
        agent.video_viewer = Some(crate::prompt_images::VideoViewerState::test_stub());

        // A non-close key keeps the viewer (and its frames), so no purge
        let before = test_support::calls();
        agent.handle_video_viewer_key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(agent.video_viewer.is_some());
        assert_eq!(
            test_support::calls(),
            before,
            "play/pause drops nothing and must not purge"
        );

        // Esc closes: the frames drop and one purge fires
        let before = test_support::calls();
        agent.handle_video_viewer_key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(agent.video_viewer.is_none());
        assert_eq!(
            test_support::calls(),
            before + 1,
            "closing the viewer must purge after the frame set drops"
        );
    }

    /// Draining inline-media placements requests a POST-DRAW purge only when live playback (a frame set) was actually dropped.
    /// Image-only clears must not, and the purge must never run synchronously (these paths sit inside `draw`).
    /// Serialized: the deferred-request flag is process-wide.
    #[test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    fn inline_media_clear_defers_release_only_for_video() {
        test_support::install_counting_hook();
        // Drain any stale request left by an earlier test in this group.
        crate::memory_release::run_deferred_release();

        let mut agent = make_agent();

        // Image-only placements active: clear drops no frames, so no request
        agent.inline_media_active = true;
        let before = test_support::calls();
        let _ = agent.take_inline_media_clear_escapes();
        crate::memory_release::run_deferred_release();
        assert_eq!(
            test_support::calls(),
            before,
            "an image-only media clear must not purge"
        );

        // Active inline playback: no purge synchronously; the deferred drain runs it (one purge)
        agent.inline_media_active = true;
        agent.inline_video = Some(stub_inline_video());
        let before = test_support::calls();
        let _ = agent.take_inline_media_clear_escapes();
        assert!(agent.inline_video.is_none());
        assert_eq!(
            test_support::calls(),
            before,
            "draw-path video stop must never purge synchronously"
        );
        crate::memory_release::run_deferred_release();
        assert_eq!(
            test_support::calls(),
            before + 1,
            "the post-draw drain must purge the dropped frame set"
        );

        // Orphaned playback: frames finished loading after the media scrolled off (no active flag, no placements)
        // The drain must still stop the video and request its purge
        agent.inline_media_active = false;
        agent.inline_video = Some(stub_inline_video());
        let before = test_support::calls();
        assert!(agent.take_inline_media_clear_escapes().is_none());
        assert!(
            agent.inline_video.is_none(),
            "orphaned playback must be stopped by the drain"
        );
        crate::memory_release::run_deferred_release();
        assert_eq!(test_support::calls(), before + 1);

        // Nothing at all: the early no-placement return, so no request
        let before = test_support::calls();
        let _ = agent.take_inline_media_clear_escapes();
        crate::memory_release::run_deferred_release();
        assert_eq!(
            test_support::calls(),
            before,
            "a no-op clear must not purge"
        );
    }

    /// A click on a picture (or its frame) grows just that picture, a second click shrinks it, and neither opens the
    /// system app; the `[Open]` button still does.
    #[test]
    fn a_click_toggles_only_the_picture_hit_and_open_still_opens() {
        use ratatui::layout::Rect;
        let mut agent = make_agent();
        let id = agent
            .scrollback
            .push_block(crate::scrollback::block::RenderBlock::stub(
                "x",
                ratatui::style::Color::Blue,
            ));
        let (a, b) = (
            std::path::PathBuf::from("/tmp/a.png"),
            std::path::PathBuf::from("/tmp/b.png"),
        );
        agent.pane_areas.scrollback = Rect::new(0, 0, 100, 40);
        agent.inline_media_hits.media_areas = vec![
            (Rect::new(0, 1, 30, 10), a.clone(), id, 1),
            (Rect::new(40, 1, 30, 10), b.clone(), id, 1),
        ];
        agent.inline_media_hits.open_buttons = vec![(Rect::new(0, 12, 6, 1), a.clone())];
        let open = |agent: &crate::app::agent_view::AgentView| {
            let mut paths: Vec<_> = agent
                .scrollback
                .get_by_id(id)
                .unwrap()
                .media_expanded
                .keys()
                .cloned()
                .collect();
            paths.sort();
            paths
        };
        assert!(agent.handle_inline_media_click(5, 5).is_some());
        assert_eq!(open(&agent), vec![a.clone()], "only the hit picture grows");
        assert!(agent.toast.is_none(), "a picture click opens nothing");
        assert!(agent.handle_inline_media_click(45, 5).is_some());
        assert_eq!(open(&agent), vec![a.clone(), b.clone()]);
        assert!(agent.handle_inline_media_click(5, 5).is_some());
        assert_eq!(open(&agent), vec![b.clone()], "a second click shrinks it");
        assert!(agent.toast.is_none());
        assert!(agent.handle_inline_media_click(2, 12).is_some());
        assert!(agent.toast.is_some(), "[Open] still opens the file");
        assert_eq!(open(&agent), vec![b], "[Open] does not resize");
    }

    /// Installing freshly-extracted frames purges the PREVIOUS playback's frame set (deferred), and never purges on first install.
    #[test]
    #[serial_test::serial(MEMORY_RELEASE_DEFER)]
    fn replace_inline_video_defers_release_only_when_replacing() {
        test_support::install_counting_hook();
        crate::memory_release::run_deferred_release();

        let mut agent = make_agent();

        // First install: nothing drops, so no request
        let before = test_support::calls();
        agent.replace_inline_video(stub_inline_video());
        crate::memory_release::run_deferred_release();
        assert_eq!(
            test_support::calls(),
            before,
            "first frame-set install drops nothing and must not purge"
        );

        // Replacement: the old frame set drops, so a deferred purge
        let before = test_support::calls();
        agent.replace_inline_video(stub_inline_video());
        assert_eq!(
            test_support::calls(),
            before,
            "tick-path replacement must never purge synchronously"
        );
        crate::memory_release::run_deferred_release();
        assert_eq!(test_support::calls(), before + 1);
    }

    /// Oversized payloads (at or above the cap) are handed back for transient use and never inserted.
    /// Repeated oversized loads therefore cannot grow the cache.
    #[test]
    fn oversized_media_bytes_stay_transient_and_never_accumulate() {
        let mut cache = std::collections::HashMap::new();
        let p = |s: &str| crate::prompt_images::MediaKey::from(std::path::PathBuf::from(s));

        assert!(
            super::cache_inline_media_bytes(&mut cache, &p("/small"), vec![0; 4], 16).is_none()
        );
        assert!(cache.contains_key(&p("/small")));

        let back = super::cache_inline_media_bytes(&mut cache, &p("/big-1"), vec![0; 16], 16);
        assert_eq!(
            back.as_ref().map(Vec::len),
            Some(16),
            "oversized returned transient"
        );
        assert!(!cache.contains_key(&p("/big-1")), "oversized never cached");

        let _ = super::cache_inline_media_bytes(&mut cache, &p("/big-2"), vec![0; 64], 16);
        let _ = super::cache_inline_media_bytes(&mut cache, &p("/big-2"), vec![0; 64], 16);
        assert_eq!(
            cache.len(),
            1,
            "successive oversized loads accumulate nothing"
        );

        // Under-cap inserts still evict down to the bound.
        assert!(
            super::cache_inline_media_bytes(&mut cache, &p("/small-2"), vec![0; 15], 16).is_none()
        );
        assert!(cache.values().map(Vec::len).sum::<usize>() <= 16);
    }

    /// Closing the image viewer drops the decoded overlay image; purge synchronously (input path), exactly once.
    #[test]
    fn image_viewer_close_releases_retained_memory() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        test_support::install_counting_hook();

        let mut agent = make_agent();
        agent.image_viewer = Some(
            crate::prompt_images::ImageViewerState::open_from_path_deferred(std::path::Path::new(
                "x.png",
            )),
        );
        let before = test_support::calls();
        agent.handle_image_viewer_key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(agent.image_viewer.is_none());
        assert_eq!(
            test_support::calls(),
            before + 1,
            "closing the image viewer must purge after the image drops"
        );
    }

    /// R-449: the MCP thumbnail goes through the same inline-media path as generated images: Kitty
    /// transmit + place escapes on a Kitty-protocol terminal, nothing on a terminal without graphics.
    #[test]
    fn mcp_image_thumbnail_emits_kitty_escapes_and_nothing_without_graphics() {
        use crate::scrollback::block::BlockContent;
        use crate::terminal::image::{GraphicsProtocol, set_protocol_for_test};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.mcp.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([1, 2, 3, 255]))
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        let mut block = crate::scrollback::blocks::tool::UseToolCallBlock::new("pw__shot");
        block.image_ref = crate::prompt_images::ScrollbackImageRef::from_path(&path);
        // The overlay check reads the process-wide minimal-mode switch; hold the lock its tests flip it under.
        let _modes = crate::theme::cache::pin_theme();
        let kitty = set_protocol_for_test(GraphicsProtocol::Kitty);
        let placement = crate::scrollback::render::InlineMediaPlacement {
            info: block.inline_media().expect("thumbnail"),
            screen_rect: ratatui::layout::Rect::new(0, 0, 20, 6),
            full_rows: 6,
            top_crop_rows: 0,
            filepath_screen_rect: None,
            open_button_screen_rect: None,
            has_button_row: true,
            entry_id: crate::scrollback::EntryId::new(0),
            size: crate::inline_media_ffmpeg::MediaSize::Plain,
        };
        {
            let mut agent = make_agent();
            let esc = agent.build_inline_media_escapes(&placement).unwrap();
            assert!(esc.contains("a=t"), "transmits: {esc:?}");
            assert!(esc.contains("a=p"), "places: {esc:?}");
        }
        drop(kitty);
        {
            let _g = set_protocol_for_test(GraphicsProtocol::None);
            let mut agent = make_agent();
            assert!(agent.build_inline_media_escapes(&placement).is_none());
        }
    }
}
