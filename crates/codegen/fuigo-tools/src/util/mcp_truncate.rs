//! Shared size-bounding for MCP/text tool output.
//!
//! Large payloads (e.g. Sentry attachment base64 resources) must not land
//! fully in chat state: they inflate the token estimate and trigger premature
//! auto-compact.
//!
//! # Configurable limit
//!
//! Default [`MCP_MAX_OUTPUT_BYTES`] (20_000). Effective limit (highest first):
//!
//! 1. [`TruncationCfg`](crate::types::resources::TruncationCfg) per-tool /
//!    MCP-specific (`mcp_max_output_bytes` — e.g. a winning repo-level
//!    `[mcp] max_output_bytes`, seeded per session by the shell) / default,
//!    when present in resources
//! 2. Host-seeded effective limit via [`set_mcp_max_output_bytes`] (host
//!    resolves requirements > env > config > remote config > default once at
//!    bootstrap / remote-config refresh and stores the result)
//! 3. When host has not seeded (`0`): env
//!    [`ENV_FUIGO_MAX_MCP_OUTPUT_BYTES`] / [`ENV_MAX_MCP_OUTPUT_BYTES`]
//! 4. Built-in default

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::types::output::{MCPOutputDetails, ToolOutput};
use crate::types::tool::ToolKind;
use crate::util::base64_images::{
    ExtractionResult, IMAGE_CONTENT_PLACEHOLDER, extract_base64_images,
};
use crate::util::query_tools::{QueryTools, examples_clause};
use crate::util::truncate::format_bytes;

/// Default inline limit for MCP tool output in chat state (bytes, not tokens).
pub const MCP_MAX_OUTPUT_BYTES: usize = 20_000;

/// Env override for the MCP inline output cap (bytes).
/// Some agents use `MAX_MCP_OUTPUT_TOKENS`; we bound by **bytes** because
/// truncation is byte-oriented (`truncate_str`).
pub const ENV_MAX_MCP_OUTPUT_BYTES: &str = "MAX_MCP_OUTPUT_BYTES";

/// Fuigo-native env override for the MCP inline output cap (bytes).
pub const ENV_FUIGO_MAX_MCP_OUTPUT_BYTES: &str = "FUIGO_MAX_MCP_OUTPUT_BYTES";

/// Process-wide effective limit. `0` = host has not seeded; fall through to
/// env / default. The shell writes the *fully resolved* stack here so free-
/// function tool dispatch (no live `Config`) sees the same value.
static EFFECTIVE_MCP_MAX_OUTPUT_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Host (shell) sets the fully-resolved MCP output cap in bytes.
///
/// Pass the already-resolved limit (requirements > env > config > remote config >
/// default). Pass `0` only in tests to clear and fall through to env / default.
pub fn set_mcp_max_output_bytes(bytes: usize) {
    EFFECTIVE_MCP_MAX_OUTPUT_BYTES.store(bytes, Ordering::Relaxed);
}

/// Parse a positive byte limit from an env var. Zero / unparseable → `None`.
fn parse_positive_bytes_env(name: &str) -> Option<usize> {
    let raw = std::env::var(name).ok()?;
    let n = raw.trim().parse::<u64>().ok()?;
    usize::try_from(n).ok().filter(|n| *n > 0)
}

/// Env tier: `FUIGO_MAX_MCP_OUTPUT_BYTES` then `MAX_MCP_OUTPUT_BYTES`.
///
/// Fuigo-native wins when both are set. Positive integers only. Used by the
/// shell resolver and as the standalone fallback when the host has not called
/// [`set_mcp_max_output_bytes`].
pub fn mcp_max_output_bytes_from_env() -> Option<usize> {
    parse_positive_bytes_env(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES)
        .or_else(|| parse_positive_bytes_env(ENV_MAX_MCP_OUTPUT_BYTES))
}

/// Effective MCP inline output cap for this process.
///
/// Host-seeded value if set; otherwise env; otherwise [`MCP_MAX_OUTPUT_BYTES`].
pub fn mcp_max_output_bytes() -> usize {
    match EFFECTIVE_MCP_MAX_OUTPUT_BYTES.load(Ordering::Relaxed) {
        0 => mcp_max_output_bytes_from_env().unwrap_or(MCP_MAX_OUTPUT_BYTES),
        n => n,
    }
}

pub(crate) const LONG_LINE_BYTES: usize = 2_000;

/// How a truncated MCP payload is saved and described to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpDumpKind {
    LongLineJson,
    Json,
    LongLineText,
    Other,
}

impl McpDumpKind {
    pub(crate) fn classify(text: &str) -> Self {
        let trimmed = text.trim();
        let is_json = matches!(trimmed.as_bytes().first(), Some(b'{' | b'['))
            && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok();
        let has_long_line = text.lines().map(str::len).max().unwrap_or(0) > LONG_LINE_BYTES;
        match (is_json, has_long_line) {
            (true, true) => Self::LongLineJson,
            (true, false) => Self::Json,
            (false, true) => Self::LongLineText,
            (false, false) => Self::Other,
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::LongLineJson | Self::Json => "json",
            Self::LongLineText | Self::Other => "txt",
        }
    }

    pub(crate) fn steer(self, shell: &str, tools: QueryTools) -> String {
        match self {
            Self::LongLineJson => format!(
                " The full output is valid JSON with a very long line, so \
                 grep/read_file are ineffective on it — use `{shell}` to query the \
                 saved file{eg}.",
                eg = examples_clause(&tools.json_tools()),
            ),
            Self::Json => format!(
                " The full output is valid JSON saved to the file above; use \
                 `{shell}` to query it{eg}.",
                eg = examples_clause(&tools.json_tools()),
            ),
            Self::LongLineText => format!(
                " The full output has a very long line, so grep/read_file are \
                 ineffective on it — use `{shell}` to slice/search the saved \
                 file{eg}.",
                eg = examples_clause(&tools.text_tools()),
            ),
            Self::Other => String::new(),
        }
    }
}

pub const SCREEN_PHOTOS: &str = "images/screen";

/// Resolved settings for truncating one MCP payload (inline limit, dump dir,
/// shell tool name, call id). Build with [`McpTruncateContext::from_resources`].
pub struct McpTruncateContext {
    pub(crate) max_output_bytes: usize,
    pub(crate) session_folder: Option<PathBuf>,
    /// The session's writer: the dump goes through it (design F5 §5.4.2). Without one the dump is skipped (F5-C4):
    /// a session folder is never written by path.
    pub(crate) session_writer: Option<fuigo_session_writer::SessionWriter>,
    pub(crate) shell_tool: String,
    pub(crate) call_id: String,
    /// The attached client draws MCP image thumbnails ([`crate::types::resources::InlineImagePreviews`]); only then
    /// is a preview saved.
    pub(crate) inline_previews: bool,
}

impl McpTruncateContext {
    pub async fn from_resources(
        resources: &crate::types::resources::SharedResources,
        call_id: &str,
        tool_key: &str,
    ) -> Self {
        let resolved_default = mcp_max_output_bytes();
        let guard = resources.lock().await;
        Self {
            max_output_bytes: guard
                .get::<crate::types::resources::TruncationCfg>()
                .map(|cfg| cfg.0.mcp_max_output_bytes_for(tool_key, resolved_default))
                .unwrap_or(resolved_default),
            session_folder: guard
                .get::<crate::types::resources::SessionFolder>()
                .map(|f| f.0.clone()),
            session_writer: guard
                .get::<crate::types::resources::SessionFolderWriter>()
                .map(|w| w.0.clone()),
            shell_tool: guard
                .get::<crate::types::template_renderer::TemplateRenderer>()
                .and_then(|r| r.tool_for_kind(ToolKind::Execute))
                .map(str::to_string)
                .unwrap_or_else(|| "bash".to_string()),
            call_id: call_id.to_string(),
            inline_previews: guard
                .get::<crate::types::resources::InlineImagePreviews>()
                .is_some_and(|f| f.0.load(std::sync::atomic::Ordering::Relaxed)),
        }
    }
}

/// Map a `call_id` to safe filename chars so a `/` or `..` in a wire-supplied
/// id (only validated as non-empty) cannot escape the session `mcp/` dir.
fn sanitized_stem(call_id: &str) -> String {
    call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Save a full output as `mcp/<stem>.<ext>`, or `<stem>-2.<ext>`, `-3` and on when the name is taken, and return the
/// name used. Never overwrites: call ids can repeat in a session, and the earlier result still points at its file.
async fn save_dump(
    writer: fuigo_session_writer::SessionWriter,
    stem: String,
    ext: &'static str,
    bytes: Vec<u8>,
) -> std::io::Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let mut n = 1usize;
        loop {
            let name = match n {
                1 => format!("{stem}.{ext}"),
                n => format!("{stem}-{n}.{ext}"),
            };
            let rel = PathBuf::from("mcp").join(name);
            match writer.create_new_sync(&rel, &bytes) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                written => return written.map(|()| rel),
            }
        }
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Truncate `text` in place when over the limit, dumping the full payload to
/// the session `mcp/` dir (when available) with a pointer appended. `images` is how many were extracted from
/// `text`: placeholders the cut removed are put back, since the pager counts them to find the saved previews.
async fn truncate_mcp_text(
    text: &mut String,
    images: usize,
    trunc_ctx: &McpTruncateContext,
    screen: bool,
) {
    if text.len() <= trunc_ctx.max_output_bytes {
        return;
    }

    let total_bytes = text.len();
    let kind = McpDumpKind::classify(text.as_str());

    let stem = sanitized_stem(&trunc_ctx.call_id);
    let file_hint = if let Some(folder) = trunc_ctx.session_folder.as_ref().filter(|_| !screen) {
        // The full MCP output is session content: `<session>/mcp/` 0700 and the dump 0600 (P150, S14).
        let bytes = text.as_bytes().to_vec();
        let written = if let Some(writer) = &trunc_ctx.session_writer {
            save_dump(writer.clone(), stem, kind.extension(), bytes).await
        } else {
            // Never written by path: the dump is skipped (warned below) and the output stays inline-truncated.
            drop(bytes);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no session writer: refusing to write the session folder by path",
            ))
        };
        match written {
            Ok(rel) => format!(
                " Full output written to: {}.",
                folder.join(rel).to_string_lossy()
            ),
            Err(e) => {
                tracing::warn!(
                    folder = %folder.display(),
                    call_id = %trunc_ctx.call_id,
                    error = %e,
                    "Failed to write full MCP output to file"
                );
                String::new()
            }
        }
    } else {
        String::new()
    };

    let mut truncated =
        crate::util::truncate::truncate_str(text.as_str(), trunc_ctx.max_output_bytes).to_owned();
    for _ in truncated.matches(IMAGE_CONTENT_PLACEHOLDER).count()..images {
        truncated.push('\n');
        truncated.push_str(IMAGE_CONTENT_PLACEHOLDER);
    }
    let steer = if file_hint.is_empty() {
        String::new()
    } else {
        kind.steer(&trunc_ctx.shell_tool, QueryTools::detect())
    };
    *text = format!(
        "{}\n\n[MCP output truncated: showing first {} of {}.{}{}]",
        truncated,
        format_bytes(trunc_ctx.max_output_bytes as u64),
        format_bytes(total_bytes as u64),
        file_hint,
        steer,
    );
}

/// Bound the `MCP`/`Text` variants to the inline size limit, keeping a preview
/// and dumping the text that remains after any MCP image extract. Other
/// variants pass through. MCP data-URI images go into `extracted_images`
/// before the bound.
pub async fn truncate_tool_output(
    mut output: ToolOutput,
    trunc_ctx: &McpTruncateContext,
) -> ToolOutput {
    match &mut output {
        ToolOutput::MCP(mcp) => {
            let raw = match mcp.output_mut() {
                MCPOutputDetails::OkayOutput(t) | MCPOutputDetails::Error(t) => std::mem::take(t),
            };
            let ExtractionResult { mut text, images } = extract_base64_images(raw);
            let screen = mcp.screen_content;
            let dir = if screen { SCREEN_PHOTOS } else { "images" };
            save_preview_images(&images, trunc_ctx, dir).await;
            truncate_mcp_text(&mut text, images.len(), trunc_ctx, screen).await;
            mcp.extracted_images = images;
            match mcp.output_mut() {
                MCPOutputDetails::OkayOutput(t) | MCPOutputDetails::Error(t) => {
                    *t = text;
                }
            }
        }
        ToolOutput::Text(text_out) => {
            truncate_mcp_text(&mut text_out.text, 0, trunc_ctx, false).await;
        }
        _ => {}
    }
    output
}

/// File name of an MCP call's saved preview under `<session>/images/`. The pager derives the same name from the
/// ACP tool call id, so no path ever rides on the tool output, the ACP update or the session's saved updates.
pub fn mcp_preview_file_name(call_id: &str) -> String {
    mcp_preview_file_name_at(call_id, 0)
}

/// File name of the preview of an MCP call's image number `index` (from 0): the first keeps
/// [`mcp_preview_file_name`], the next are `<call id>.mcp-2.png`, `<call id>.mcp-3.png` and on.
pub fn mcp_preview_file_name_at(call_id: &str, index: usize) -> String {
    match index {
        0 => format!("{}.mcp.png", sanitized_stem(call_id)),
        n => format!("{}.mcp-{}.png", sanitized_stem(call_id), n + 1),
    }
}

/// Largest MCP preview, per side, before anything is decoded.
const PREVIEW_MAX_SIDE: u32 = 8192;
/// Decoder allocation cap for one MCP preview.
const PREVIEW_MAX_ALLOC: u64 = 128 * 1024 * 1024;

/// Decode an MCP image (PNG, JPEG, GIF or WebP only) under explicit limits and re-encode it as PNG, so the draw
/// path only ever sends PNG bytes and never decodes a tool-supplied file. A PNG that decodes within the limits is
/// kept as it is (no re-encode). `None` for any other format, a side over [`PREVIEW_MAX_SIDE`] (refused from the
/// header, before the pixels), more than [`PREVIEW_MAX_ALLOC`], or bad data.
fn preview_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use image::ImageFormat;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let format = reader.format()?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(PREVIEW_MAX_SIDE);
    limits.max_image_height = Some(PREVIEW_MAX_SIDE);
    limits.max_alloc = Some(PREVIEW_MAX_ALLOC);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    if format == ImageFormat::Png {
        return Some(bytes.to_vec());
    }
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
        .ok()?;
    Some(png)
}

/// Largest saved preview PNG; the pager refuses inline media from 64 MiB.
const PREVIEW_MAX_PNG_BYTES: usize = 32 * 1024 * 1024;

/// Preview decodes in flight at once, process-wide (each may hold up to [`PREVIEW_MAX_ALLOC`]).
static PREVIEW_DECODES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// How long a tool result waits for its preview (a decode slot, then the decode) before it goes out without one.
const PREVIEW_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Run `work` on a blocking thread holding one of `slots`, giving up after `deadline` (the wait for a slot included).
/// A decode that outlives the deadline keeps its slot until it returns, so the cap holds while it still runs.
async fn bounded_blocking<T: Send + 'static>(
    slots: &'static tokio::sync::Semaphore,
    deadline: std::time::Duration,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    tokio::time::timeout(deadline, async move {
        let slot = slots.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            work()
        })
        .await
        .ok()?
    })
    .await
    .ok()?
}

/// The one `images/` writer of a session folder, so every preview save of that session (concurrent ones and
/// subagents writing the same folder included) shares one byte count against the 1 GB budget.
/// shortcut: an entry stays for the life of the process (a few bytes per session folder that saved a preview); evict
/// on session close if a process ever serves very many sessions.
fn preview_writer(
    folder: &std::path::Path,
    dir: &'static str,
) -> crate::implementations::fuigo_build::storage::SessionFileWriter {
    use crate::implementations::fuigo_build::storage::SessionFileWriter;
    static WRITERS: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashMap<PathBuf, SessionFileWriter>>,
    > = std::sync::LazyLock::new(Default::default);
    WRITERS
        .lock()
        .entry(folder.join(dir))
        .or_insert_with(|| SessionFileWriter::new(dir, "png"))
        .clone()
}

/// Save every image of an MCP result as its preview ([`mcp_preview_file_name_at`]), one after the other, the decodes
/// all within one [`PREVIEW_DEADLINE`]: an image not saved by then stays text (the pager counts it as `+N more`).
async fn save_preview_images(
    images: &[crate::util::base64_images::ExtractedImage],
    ctx: &McpTruncateContext,
    dir: &'static str,
) {
    if !ctx.inline_previews {
        return;
    }
    // One deadline for the batch, checked between images: a write already started is never cut short
    let deadline = tokio::time::Instant::now() + PREVIEW_DEADLINE;
    for (index, image) in images.iter().enumerate() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        save_preview_image(image, index, left, ctx, dir).await;
    }
}

/// Save an MCP result's image number `index` as `<session>/images/<call id>.mcp.png` (`.mcp-2.png` and on for the
/// later ones; through the session writer, owner-only,
/// within the session's shared `images/` byte budget), so a terminal that draws thumbnails shows it the way it shows a
/// generated image. Nothing is saved unless the attached client draws thumbnails, without a session writer, when
/// [`preview_png`] refuses the bytes or is not done within `decode_deadline` (the tool result then goes out as
/// text), or over [`PREVIEW_MAX_PNG_BYTES`]; the bytes are never logged. Returns the saved path.
async fn save_preview_image(
    image: &crate::util::base64_images::ExtractedImage,
    index: usize,
    decode_deadline: std::time::Duration,
    ctx: &McpTruncateContext,
    dir: &'static str,
) -> Option<PathBuf> {
    use crate::implementations::fuigo_build::storage::SessionFiles;
    use base64::Engine as _;
    if !ctx.inline_previews {
        return None;
    }
    let folder = ctx.session_folder.clone()?;
    let files = SessionFiles::new(folder.clone(), Some(ctx.session_writer.clone()?));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .ok()?;
    let png = bounded_blocking(&PREVIEW_DECODES, decode_deadline, move || {
        preview_png(&bytes)
    })
    .await?;
    if png.len() > PREVIEW_MAX_PNG_BYTES {
        return None;
    }
    match preview_writer(&folder, dir)
        .save_named(&files, &mcp_preview_file_name_at(&ctx.call_id, index), &png)
        .await
    {
        Ok(path) => Some(path),
        Err(e) => {
            tracing::debug!(error = %e, "MCP image preview not saved");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real PNG big enough (noise defeats compression) to pass the extractor's tiny-icon floor.
    fn noise_png() -> Vec<u8> {
        let img = image::RgbaImage::from_fn(64, 64, |x, y| {
            let v = (x * 131 + y * 251 + x * y * 17) as u8;
            image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
        });
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn screenshot_output(png: &[u8]) -> ToolOutput {
        image_output(png, "png")
    }

    fn image_output(bytes: &[u8], subtype: &str) -> ToolOutput {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
            "browser_take_screenshot".into(),
            "playwright".into(),
            format!("Took a screenshot\ndata:image/{subtype};base64,{b64}"),
        ))
    }

    /// A noise image of `w`x`h` encoded as `format` (noise keeps it over the extractor's tiny-icon floor).
    fn noise_image(w: u32, h: u32, format: image::ImageFormat) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            let v = (x * 131 + y * 251 + x * y * 17) as u8;
            image::Rgb([v, v.wrapping_mul(3), v ^ 0x5a])
        });
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), format)
            .unwrap();
        out
    }

    /// The saved preview is a PNG with the same pixels as `original`.
    fn assert_same_pixels(path: &std::path::Path, original: &[u8]) {
        let saved = std::fs::read(path).unwrap();
        assert_eq!(
            image::guess_format(&saved).unwrap(),
            image::ImageFormat::Png,
            "only PNG is saved"
        );
        assert_eq!(
            image::load_from_memory(&saved).unwrap().to_rgba8(),
            image::load_from_memory(original).unwrap().to_rgba8()
        );
    }

    /// Where the preview of the call `cfg` describes is saved.
    fn preview_path(cfg: &McpTruncateContext) -> PathBuf {
        cfg.session_folder
            .as_ref()
            .unwrap()
            .join("images")
            .join(mcp_preview_file_name(&cfg.call_id))
    }

    /// The serialized output carries no path and no preview field (only the pager derives the name).
    fn assert_no_path_in(out: &ToolOutput, dir: &std::path::Path) {
        let json = serde_json::to_string(out).unwrap();
        assert!(!json.contains("preview"), "{json:.200}");
        assert!(!json.contains(&dir.display().to_string()), "{json:.200}");
    }

    /// An MCP result of `text` cut at 20,000 bytes: the text the model gets and the number of extracted images.
    async fn capped(text: String) -> (String, usize) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let output = ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
            "tool".into(),
            "server".into(),
            text,
        ));
        let ToolOutput::MCP(mcp) = truncate_tool_output(output, &cfg).await else {
            panic!("expected MCP");
        };
        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        (text.clone(), mcp.extracted_images.len())
    }

    fn png_data_uri() -> String {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(noise_png());
        format!("data:image/png;base64,{b64}")
    }

    #[tokio::test]
    async fn screen_previews_stay_with_photos_and_long_titles_are_not_dumped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_owned(), 100);
        let mut output = crate::types::output::MCPOutput::okay_output(
            "computer".into(),
            "screen".into(),
            format!("{}\n{}", "window".repeat(100), png_data_uri()),
        );
        output.screen_content = true;
        truncate_tool_output(ToolOutput::MCP(output), &cfg).await;
        assert!(!dir.path().join("mcp").exists());
        assert!(!preview_path(&cfg).exists());
        let photos = dir.path().join(SCREEN_PHOTOS);
        assert!(photos.join(mcp_preview_file_name(&cfg.call_id)).is_file());
    }

    #[tokio::test]
    async fn an_image_after_a_long_text_keeps_its_placeholder() {
        let (text, images) = capped(format!("{}\n{}", "x".repeat(30_000), png_data_uri())).await;
        assert_eq!(images, 1);
        assert_eq!(text.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 1);
        assert!(text.find(IMAGE_CONTENT_PLACEHOLDER) < text.find("[MCP output truncated:"));
    }

    #[tokio::test]
    async fn only_the_lost_placeholders_are_put_back() {
        let uri = png_data_uri();
        let (text, images) = capped(format!("{uri}\n{}\n{uri}", "x".repeat(30_000))).await;
        assert_eq!(images, 2);
        assert_eq!(text.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 2);
    }

    #[tokio::test]
    async fn placeholder_words_without_an_image_add_none() {
        let words = format!("{IMAGE_CONTENT_PLACEHOLDER}\n").repeat(800);
        assert!(words.len() > 30_000);
        let in_cut = words[..20_000].matches(IMAGE_CONTENT_PLACEHOLDER).count();
        let (text, images) = capped(words).await;
        assert_eq!(images, 0);
        assert_eq!(text.matches(IMAGE_CONTENT_PLACEHOLDER).count(), in_cut);
    }

    /// Every image of a result gets its own preview, in order: the first under the call's preview name, the next
    /// under `.mcp-2.png`.
    #[tokio::test]
    async fn every_image_of_a_result_gets_its_own_preview() {
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let first = noise_image(64, 64, image::ImageFormat::Png);
        let second = noise_image(48, 80, image::ImageFormat::Png);
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let output = ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
            "browser_take_screenshot".into(),
            "playwright".into(),
            format!(
                "Took two screenshots\ndata:image/png;base64,{}\ndata:image/png;base64,{}",
                b64(&first),
                b64(&second)
            ),
        ));
        truncate_tool_output(output, &cfg).await;
        let images = dir.path().join("images");
        assert_same_pixels(&images.join(mcp_preview_file_name(&cfg.call_id)), &first);
        assert_same_pixels(
            &images.join(mcp_preview_file_name_at(&cfg.call_id, 1)),
            &second,
        );
        assert_eq!(
            mcp_preview_file_name_at(&cfg.call_id, 1),
            format!("{}.mcp-2.png", sanitized_stem(&cfg.call_id))
        );
    }

    /// R-449 note 2: a JPEG is decoded under limits off the draw thread and saved as a PNG, so the terminal
    /// never decodes it.
    #[tokio::test]
    async fn a_normal_jpeg_becomes_a_png_preview() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let jpeg = noise_image(64, 64, image::ImageFormat::Jpeg);
        truncate_tool_output(image_output(&jpeg, "jpeg"), &cfg).await;
        let path = preview_path(&cfg);
        assert!(path.to_string_lossy().ends_with(".mcp.png"), "{path:?}");
        let bytes = std::fs::read(&path).expect("preview saved");
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Png
        );
        let saved = image::load_from_memory(&bytes).unwrap();
        assert_eq!((saved.width(), saved.height()), (64, 64));
    }

    /// R-449 note 2: a valid JPEG one pixel wider than the cap is refused from its header (the limits), not
    /// decoded; it would decode fine without them. Nothing is written and the row stays text.
    #[tokio::test]
    async fn an_oversized_jpeg_is_refused_without_decoding_its_pixels() {
        let jpeg = noise_image(PREVIEW_MAX_SIDE + 1, 2, image::ImageFormat::Jpeg);
        assert!(
            image::load_from_memory(&jpeg).is_ok(),
            "a real image: only the limits refuse it"
        );
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let ToolOutput::MCP(out) = truncate_tool_output(image_output(&jpeg, "jpeg"), &cfg).await
        else {
            panic!("expected MCP");
        };
        assert_eq!(out.extracted_images.len(), 1, "the model still gets it");
        assert!(!dir.path().join("images").exists(), "nothing written");
    }

    /// R-449 note 2: BMP and TIFF are not MCP preview formats (they never display at rest).
    #[test]
    fn bmp_and_tiff_are_not_previewed() {
        for format in [image::ImageFormat::Bmp, image::ImageFormat::Tiff] {
            assert!(
                preview_png(&noise_image(64, 64, format)).is_none(),
                "{format:?}"
            );
        }
        assert!(preview_png(&noise_image(64, 64, image::ImageFormat::Png)).is_some());
    }

    /// R-449 note 3: with no attached client that draws thumbnails (IDE, ACP, iTerm2, Windows, minimal mode) nothing
    /// is written.
    #[tokio::test]
    async fn no_preview_is_saved_for_a_client_that_does_not_draw_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        cfg.inline_previews = false;
        let out = truncate_tool_output(screenshot_output(&noise_png()), &cfg).await;
        assert_no_path_in(&out, dir.path());
        assert!(!dir.path().join("images").exists(), "nothing written");
    }

    /// An MCP screenshot is saved beside generated images under its call id; the output (and so the ACP
    /// update and the saved session) carries no path. Another call gets its own file.
    #[tokio::test]
    async fn mcp_image_is_saved_as_a_preview_beside_generated_images() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let png = noise_png();
        let out = truncate_tool_output(screenshot_output(&png), &cfg).await;
        let first = preview_path(&cfg);
        assert_same_pixels(&first, &png);
        assert_no_path_in(&out, dir.path());
        let ToolOutput::MCP(mcp) = &out else {
            panic!("expected MCP");
        };
        assert_eq!(
            mcp.extracted_images.len(),
            1,
            "the model still gets the image"
        );
        cfg.call_id = "call-two".into();
        truncate_tool_output(screenshot_output(&png), &cfg).await;
        assert_ne!(preview_path(&cfg), first);
        assert_same_pixels(&preview_path(&cfg), &png);
        assert_same_pixels(&first, &png);
    }

    /// R-449 review (F1): a decode not done by the deadline is given up, so the tool result goes out without its
    /// preview instead of waiting for it.
    #[tokio::test]
    async fn a_slow_preview_is_given_up_at_the_deadline() {
        let slots: &'static tokio::sync::Semaphore =
            Box::leak(Box::new(tokio::sync::Semaphore::new(2)));
        let started = std::time::Instant::now();
        let got = bounded_blocking(slots, std::time::Duration::from_millis(50), || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            Some(())
        })
        .await;
        assert_eq!(got, None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "waited {:?}",
            started.elapsed()
        );
    }

    /// R-449 review (F1): at most two decodes run at once, and one that outlived its deadline still holds its slot
    /// until it returns; a third waits for a slot within its own deadline, then gives up without running.
    #[tokio::test]
    async fn preview_decodes_are_capped_even_after_a_deadline() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let slots: &'static tokio::sync::Semaphore =
            Box::leak(Box::new(tokio::sync::Semaphore::new(2)));
        let short = std::time::Duration::from_millis(20);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = std::sync::Arc::new(std::sync::Mutex::new(held));
        for _ in 0..2 {
            let held = held.clone();
            let got = bounded_blocking(slots, short, move || {
                let _ = held.lock().unwrap().recv();
                Some(())
            })
            .await;
            assert_eq!(got, None, "given up at the deadline");
        }
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let third = ran.clone();
        let got = bounded_blocking(slots, std::time::Duration::from_millis(100), move || {
            third.store(true, Ordering::SeqCst);
            Some(())
        })
        .await;
        assert_eq!(got, None);
        assert!(
            !ran.load(Ordering::SeqCst),
            "a third decode ran while two were still running"
        );
        release.send(()).unwrap();
        release.send(()).unwrap();
        let got = bounded_blocking(slots, std::time::Duration::from_secs(5), || Some(())).await;
        assert_eq!(got, Some(()), "the slots come back when the decodes return");
    }

    /// R-449 review (F1): a PNG that decodes within the limits is saved as it came (no re-encode).
    #[tokio::test]
    async fn a_png_preview_is_saved_without_a_re_encode() {
        use image::ImageEncoder as _;
        let img = image::RgbaImage::from_fn(64, 64, |x, y| {
            let v = (x * 131 + y * 251 + x * y * 17) as u8;
            image::Rgba([v, v.wrapping_mul(3), v ^ 0x5a, 255])
        });
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Best,
            image::codecs::png::FilterType::Paeth,
        )
        .write_image(&img, 64, 64, image::ExtendedColorType::Rgba8)
        .unwrap();
        assert_ne!(png, noise_png(), "differs from the default encoding");
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        truncate_tool_output(screenshot_output(&png), &cfg).await;
        assert_eq!(std::fs::read(preview_path(&cfg)).unwrap(), png);
    }

    /// R-449 review (F1): every preview save of one session folder goes through one writer, so concurrent saves
    /// share one byte count against the `images/` budget.
    #[tokio::test]
    async fn preview_saves_of_a_session_share_one_budget() {
        use crate::implementations::fuigo_build::storage::SessionFiles;
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let files = SessionFiles::new(dir.path().to_path_buf(), cfg.session_writer.clone());
        let (a, b) = (
            preview_writer(dir.path(), "images"),
            preview_writer(dir.path(), "images"),
        );
        a.save_named(&files, "x.mcp.png", b"1234").await.unwrap();
        assert_eq!(b.bytes_counted(), 4, "one count per session folder");
        let other = tempfile::tempdir().unwrap();
        assert_eq!(preview_writer(other.path(), "images").bytes_counted(), 0);
    }

    /// A second save under one call id replaces the file.
    #[tokio::test]
    async fn a_second_save_for_one_call_replaces_its_preview() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        cfg.session_writer
            .as_ref()
            .unwrap()
            .replace_atomic_sync(
                std::path::Path::new("images").join(mcp_preview_file_name(&cfg.call_id)),
                b"earlier",
            )
            .unwrap();
        let png = noise_png();
        truncate_tool_output(screenshot_output(&png), &cfg).await;
        assert_same_pixels(&preview_path(&cfg), &png);
    }

    /// Without a session writer nothing is written, and bytes that are not an image are never saved.
    #[tokio::test]
    async fn mcp_image_preview_needs_a_writer_and_a_real_image() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        cfg.session_writer = None;
        truncate_tool_output(screenshot_output(&noise_png()), &cfg).await;
        assert!(!dir.path().join("images").exists());

        let cfg = cfg_with_folder(dir.path().to_path_buf(), 20_000);
        let junk = format!("data:image/png;base64,{}", "A".repeat(4096));
        let ToolOutput::MCP(out) = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "t".into(),
                "s".into(),
                junk,
            )),
            &cfg,
        )
        .await
        else {
            panic!("expected MCP");
        };
        assert_eq!(out.extracted_images.len(), 1);
        assert!(
            !dir.path().join("images").exists(),
            "not an image: never written"
        );
    }

    fn cfg_with_folder(folder: PathBuf, max: usize) -> McpTruncateContext {
        McpTruncateContext {
            max_output_bytes: max,
            inline_previews: true,
            session_writer: Some(
                fuigo_session_writer::SessionWriter::try_claim(
                    uuid::Uuid::now_v7().to_string(),
                    &folder,
                )
                .unwrap(),
            ),
            session_folder: Some(folder),
            shell_tool: "bash".to_string(),
            call_id: "call-test".to_string(),
        }
    }

    /// Serialize tests that mutate the process-global effective limit / env.
    fn with_mcp_limit_lock<R>(f: impl FnOnce() -> R) -> R {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        f()
    }

    #[test]
    fn host_set_overrides_env_fallback() {
        with_mcp_limit_lock(|| {
            let prev = EFFECTIVE_MCP_MAX_OUTPUT_BYTES.load(Ordering::Relaxed);
            // Clear host seed; with no env, effective limit is the built-in default.
            set_mcp_max_output_bytes(0);
            let prev_max = std::env::var(ENV_MAX_MCP_OUTPUT_BYTES).ok();
            let prev_fuigo = std::env::var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES).ok();
            unsafe {
                std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES);
                std::env::remove_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES);
            }
            assert_eq!(
                mcp_max_output_bytes(),
                MCP_MAX_OUTPUT_BYTES,
                "unset host + unset env → built-in default"
            );

            set_mcp_max_output_bytes(10_000);
            assert_eq!(mcp_max_output_bytes(), 10_000, "host seed wins over env");

            set_mcp_max_output_bytes(0);
            assert_eq!(
                mcp_max_output_bytes(),
                MCP_MAX_OUTPUT_BYTES,
                "cleared host falls through to default"
            );

            unsafe {
                match prev_max {
                    Some(v) => std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES),
                }
                match prev_fuigo {
                    Some(v) => std::env::set_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES),
                }
            }
            set_mcp_max_output_bytes(prev);
        });
    }

    #[test]
    fn env_parser_rejects_zero_and_junk() {
        with_mcp_limit_lock(|| {
            let prev_max = std::env::var(ENV_MAX_MCP_OUTPUT_BYTES).ok();
            let prev_fuigo = std::env::var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES).ok();
            unsafe {
                std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES);
                std::env::remove_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES);
            }
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "0") };
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "not-a-number") };
            assert_eq!(mcp_max_output_bytes_from_env(), None);

            unsafe { std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, "12345") };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(12_345));

            // FUIGO_* wins over MAX_* when both set.
            unsafe { std::env::set_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES, "99999") };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(99_999));

            unsafe { std::env::remove_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES) };
            assert_eq!(mcp_max_output_bytes_from_env(), Some(12_345));

            unsafe {
                match prev_max {
                    Some(v) => std::env::set_var(ENV_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_MAX_MCP_OUTPUT_BYTES),
                }
                match prev_fuigo {
                    Some(v) => std::env::set_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES, v),
                    None => std::env::remove_var(ENV_FUIGO_MAX_MCP_OUTPUT_BYTES),
                }
            }
        });
    }

    #[tokio::test]
    async fn text_over_limit_truncates_and_dumps_full_payload() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 100);
        let full = "x".repeat(5_000);

        let out = truncate_tool_output(ToolOutput::Text(full.clone().into()), &cfg).await;

        let ToolOutput::Text(t) = out else {
            panic!("expected Text");
        };
        assert!(t.text.len() < full.len());
        assert!(t.text.starts_with(&"x".repeat(100)), "preview prefix kept");
        assert!(t.text.contains("[MCP output truncated:"));
        assert!(t.text.contains("Full output written to:"));

        let dump = dir.path().join("mcp").join("call-test.txt");
        assert_eq!(tokio::fs::read_to_string(&dump).await.unwrap(), full);
        // P150 (S14): the full MCP output is session content, owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode =
                |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dump), 0o600, "the MCP dump must be owner-only");
            assert_eq!(
                mode(&dir.path().join("mcp")),
                0o700,
                "mcp/ must be owner-only"
            );
        }
    }

    #[tokio::test]
    async fn boundary_exact_limit_untouched_one_over_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_folder(dir.path().to_path_buf(), 100);

        let at = truncate_tool_output(ToolOutput::Text("a".repeat(100).into()), &cfg).await;
        let ToolOutput::Text(t) = at else {
            panic!("expected Text")
        };
        assert_eq!(t.text, "a".repeat(100), "exactly at limit is untouched");
        assert!(
            !dir.path().join("mcp").exists(),
            "no dump when not truncated"
        );

        let over = truncate_tool_output(ToolOutput::Text("b".repeat(101).into()), &cfg).await;
        let ToolOutput::Text(t) = over else {
            panic!("expected Text")
        };
        assert!(
            t.text.contains("[MCP output truncated:"),
            "one over truncates"
        );
    }

    #[tokio::test]
    async fn traversal_in_call_id_cannot_escape_session_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = McpTruncateContext {
            max_output_bytes: 100,
            session_folder: Some(dir.path().to_path_buf()),
            session_writer: Some(
                fuigo_session_writer::SessionWriter::try_claim(
                    uuid::Uuid::now_v7().to_string(),
                    dir.path(),
                )
                .unwrap(),
            ),
            shell_tool: "bash".to_string(),
            inline_previews: false,
            call_id: "../../evil".to_string(),
        };

        let out = truncate_tool_output(ToolOutput::Text("x".repeat(5_000).into()), &cfg).await;

        let ToolOutput::Text(t) = out else {
            panic!("expected Text");
        };
        let mcp_dir = dir.path().join("mcp");
        assert!(!t.text.contains(".."), "no traversal sequence in pointer");
        let entries: Vec<_> = std::fs::read_dir(&mcp_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "exactly one dump file");
        assert!(entries[0].starts_with(&mcp_dir), "dump stayed inside mcp/");
    }

    #[tokio::test]
    async fn non_text_variant_passes_through() {
        let cfg = McpTruncateContext {
            max_output_bytes: 1,
            session_folder: None,
            session_writer: None,
            shell_tool: "bash".to_string(),
            inline_previews: false,
            call_id: "call-test".to_string(),
        };

        let out = truncate_tool_output(
            ToolOutput::SearchTool(crate::types::output::SearchToolOutput {
                result_count: 1,
                content: "anything".to_string(),
            }),
            &cfg,
        )
        .await;

        let ToolOutput::SearchTool(s) = out else {
            panic!("expected SearchTool");
        };
        assert_eq!(s.content, "anything", "passthrough leaves content intact");
    }

    #[tokio::test]
    async fn mcp_data_uri_image_survives_truncate_intact() {
        let dir = tempfile::tempdir().unwrap();
        let max = 20_000;
        let cfg = cfg_with_folder(dir.path().to_path_buf(), max);

        let payload = "A".repeat(100_000);
        let prose = "x".repeat(30_000);
        let full = format!("before data:image/png;base64,{payload} after\n{prose}");
        assert!(
            full.len() > max,
            "fixture must exceed inline cap (got {})",
            full.len()
        );

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "browser_screenshot".into(),
                "browser-use".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 1);
        assert_eq!(mcp.extracted_images[0].mime_type, "image/png");
        assert_eq!(mcp.extracted_images[0].data, payload);
        assert_eq!(mcp.extracted_images[0].data.len(), 100_000);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert!(
            text.contains(IMAGE_CONTENT_PLACEHOLDER),
            "data URI replaced with placeholder"
        );
        assert!(
            !text.contains("data:image"),
            "no data URI left for session mid-chop extraction"
        );
        assert!(
            !text.contains(&payload),
            "full payload must not remain inline"
        );
        // Truncation footer is appended after the bound, so allow overhead.
        let body_end = text
            .find("\n\n[MCP output truncated:")
            .unwrap_or(text.len());
        assert!(
            body_end <= max,
            "inline body must stay within cap: body={body_end} max={max}"
        );
        assert!(
            text.contains("[MCP output truncated:"),
            "large leftover prose still triggers truncate"
        );

        // Dump is post-extraction (full leftover text), not the raw data URI.
        let dump = dir.path().join("mcp").join("call-test.txt");
        let dump_text = tokio::fs::read_to_string(&dump).await.unwrap();
        assert!(
            dump_text.contains(IMAGE_CONTENT_PLACEHOLDER),
            "dump should keep the placeholder"
        );
        assert!(
            !dump_text.contains("data:image"),
            "dump must not re-embed the data URI"
        );
        assert!(
            !dump_text.contains(&payload),
            "dump must not contain the raw base64 payload"
        );
        assert!(
            dump_text.contains(&prose),
            "dump keeps full post-extraction prose (not the truncated preview)"
        );
    }

    #[tokio::test]
    async fn mcp_image_only_under_cap_still_extracts() {
        let cfg = McpTruncateContext {
            max_output_bytes: 20_000,
            session_folder: None,
            session_writer: None,
            shell_tool: "bash".to_string(),
            inline_previews: false,
            call_id: "call-img".to_string(),
        };
        let payload = "B".repeat(50_000);
        let full = format!("data:image/jpeg;base64,{payload}");

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "shot".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 1);
        assert_eq!(mcp.extracted_images[0].mime_type, "image/jpeg");
        assert_eq!(mcp.extracted_images[0].data, payload);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert_eq!(text, IMAGE_CONTENT_PLACEHOLDER);
        assert!(!text.contains("[MCP output truncated:"));
    }

    #[tokio::test]
    async fn mcp_multi_image_extract_then_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let max = 20_000;
        let cfg = cfg_with_folder(dir.path().to_path_buf(), max);

        let p1 = "A".repeat(40_000);
        let p2 = "B".repeat(50_000);
        let prose = "z".repeat(25_000);
        let full =
            format!("one data:image/png;base64,{p1} two data:image/jpeg;base64,{p2} end\n{prose}");

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::okay_output(
                "multi".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert_eq!(mcp.extracted_images.len(), 2);
        assert_eq!(mcp.extracted_images[0].mime_type, "image/png");
        assert_eq!(mcp.extracted_images[0].data, p1);
        assert_eq!(mcp.extracted_images[1].mime_type, "image/jpeg");
        assert_eq!(mcp.extracted_images[1].data, p2);

        let MCPOutputDetails::OkayOutput(text) = mcp.output() else {
            panic!("expected OkayOutput");
        };
        assert_eq!(text.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 2);
        assert!(!text.contains("data:image"));
        assert!(!text.contains(&p1));
        assert!(!text.contains(&p2));
        assert!(text.contains("[MCP output truncated:"));

        let dump = tokio::fs::read_to_string(dir.path().join("mcp").join("call-test.txt"))
            .await
            .unwrap();
        assert_eq!(dump.matches(IMAGE_CONTENT_PLACEHOLDER).count(), 2);
        assert!(!dump.contains("data:image"));
    }

    #[tokio::test]
    async fn mcp_error_path_extracts_before_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let max = 20_000;
        let cfg = cfg_with_folder(dir.path().to_path_buf(), max);

        let payload = "C".repeat(80_000);
        let prose = "e".repeat(30_000);
        // Space terminator so LF-wrapped prose is not absorbed into the payload.
        let full = format!("err data:image/png;base64,{payload} done\n{prose}");

        let out = truncate_tool_output(
            ToolOutput::MCP(crate::types::output::MCPOutput::errored(
                "failing_tool".into(),
                "srv".into(),
                full,
            )),
            &cfg,
        )
        .await;

        let ToolOutput::MCP(mcp) = out else {
            panic!("expected MCP");
        };
        assert!(mcp.is_error);
        assert_eq!(mcp.extracted_images.len(), 1);
        assert_eq!(mcp.extracted_images[0].mime_type, "image/png");
        assert_eq!(mcp.extracted_images[0].data, payload);

        let MCPOutputDetails::Error(text) = mcp.output() else {
            panic!("expected Error");
        };
        assert!(text.contains(IMAGE_CONTENT_PLACEHOLDER));
        assert!(!text.contains("data:image"));
        assert!(!text.contains(&payload));
        assert!(text.contains("[MCP output truncated:"));
    }

    /// Through the session's writer (design F5 §5.4.2): the dump lands owner-only under `mcp/`, and once the writer
    /// released the folder for a delete a dump writes nothing, recreates nothing and gives no file hint (1.0.40's
    /// by-path dump recreated the deleted folder).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dump_through_the_session_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "mcp-truncate-through-the-writer";
        let folder = tmp.path().join(id);
        let writer = fuigo_session_writer::SessionWriter::try_claim(id, &folder).unwrap();
        let mut ctx = cfg_with_folder(folder.clone(), 16);
        ctx.session_writer = Some(writer.clone());
        let mut text = "x".repeat(64);
        truncate_mcp_text(&mut text, 0, &ctx, false).await;
        assert!(text.contains("Full output written to"), "{text}");
        let dumps: Vec<_> = std::fs::read_dir(folder.join("mcp")).unwrap().collect();
        assert_eq!(dumps.len(), 1);

        writer.delete_tree().await.unwrap();
        let mut late = "y".repeat(64);
        truncate_mcp_text(&mut late, 0, &ctx, false).await;
        assert!(!late.contains("Full output written to"), "{late}");
        assert!(
            !folder.exists(),
            "a dump after the delete recreated the session folder"
        );
    }

    /// A provider may reuse a call id in a later turn (or a resumed session may): each result keeps its own file, and
    /// the path each one names holds that result's text.
    #[tokio::test]
    async fn a_reused_call_id_keeps_every_saved_output() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = cfg_with_folder(tmp.path().join("session"), 16);
        let mut results = Vec::new();
        for c in ["a", "b", "c"] {
            let full = c.repeat(64);
            let mut text = full.clone();
            truncate_mcp_text(&mut text, 0, &ctx, false).await;
            results.push((full, text));
        }
        for (full, text) in results {
            let path = text
                .split_once("Full output written to: ")
                .and_then(|(_, rest)| rest.split_once(".txt"))
                .map(|(stem, _)| format!("{stem}.txt"))
                .unwrap_or_else(|| panic!("no saved file named: {text}"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), full, "{path}");
        }
    }

    /// F5-C4: with no session writer the full-output dump is skipped (nothing written by path, no folder created, no
    /// file hint) and the output is still truncated inline.
    #[tokio::test]
    async fn dump_without_a_writer_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("session");
        let mut ctx = cfg_with_folder(folder.clone(), 16);
        ctx.session_writer = None;
        let mut text = "x".repeat(64);
        truncate_mcp_text(&mut text, 0, &ctx, false).await;
        assert!(text.contains("[MCP output truncated:"), "{text}");
        assert!(!text.contains("Full output written to"), "{text}");
        assert!(
            !folder.exists(),
            "a writer-less dump created the session folder"
        );
    }
}
