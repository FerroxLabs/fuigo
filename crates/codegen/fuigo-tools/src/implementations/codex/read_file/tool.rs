//! `CodexReadFileTool` — Tool trait implementation for the codex read_file format.
//!
//! Reads files via `AsyncFileSystem` and produces output in the codex
//! `L{n}: {content}` format. Supports both slice mode and indentation mode.

use std::path::PathBuf;

use crate::implementations::read_file;
use crate::types::output::{FileContent, ReadFileOutput};
use crate::types::requirements::Expr;
#[allow(unused_imports)]
use crate::types::resources::{FileSystem, SharedResources};
use crate::types::tool::{ToolKind, ToolNamespace};

use super::{indentation, slice};

// ─── Description ─────────────────────────────────────────────────────

/// Tool description. Started as the codex `create_read_file_tool()` wording;
/// now states Fuigo's whole-file default, the multi-file form and the byte cap.
const DESCRIPTION: &str = "Reads whole files by default, with 1-indexed line numbers (L{n}: content; lines longer than 500 characters are cut). Pass several paths in one call (files: [{path}, {path, offset, limit}, ...]) to read them together; use offset/limit only for very large files. An image file is returned as a picture when it is the only path; a PDF is returned as text. A call returns at most about 40 KB across its files; past that the read is truncated at a line boundary and the result names the next offset. Indentation mode expands around an anchor line.";

/// Byte cap per call (formatted `L{n}: ` lines, summed across every file in
/// the call): ~10K tokens, the same order as a shell command's output cap, so
/// one read never floods the context. Over it the read is cut at a line
/// boundary with a next-offset hint.
pub(crate) const MAX_READ_BYTES: usize = 40 * 1024;
/// Tail of the truncation hint a cut read ends with; a multi-file call treats
/// a cut file as having exhausted the shared budget.
const READ_CUT_MARKER: &str = "KB per-call cap); continue with ";

// ─── Input ───────────────────────────────────────────────────────────

/// Input for the codex `read_file` tool.
///
/// Field descriptions match codex `create_read_file_tool()` parameter descriptions.
/// One file of a multi-file codex `read_file` call.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct CodexReadFileEntry {
    /// Absolute path to the file
    pub path: String,

    /// The line number to start reading from. Must be 1 or greater. Only for very large files.
    #[serde(default)]
    pub offset: Option<usize>,

    /// The maximum number of lines to return. Only for very large files.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct CodexReadFileInput {
    /// Absolute path to the file. Omit it when passing `files`.
    #[serde(default)]
    pub file_path: String,

    /// Several files to read together in one call, each {path, offset?, limit?}. Whole files by default; the call is capped at about 40 KB in total.
    #[serde(default)]
    pub files: Option<Vec<CodexReadFileEntry>>,

    /// The line number to start reading from. Must be 1 or greater.
    #[serde(default = "defaults::offset")]
    #[schemars(range(min = 1))]
    pub offset: usize,

    /// The maximum number of lines to return.
    #[serde(default = "defaults::limit")]
    pub limit: usize,

    /// Optional mode selector: "slice" for simple ranges (default) or "indentation"
    /// to expand around an anchor line.
    #[serde(default)]
    pub mode: ReadMode,

    /// Indentation-mode configuration. Only used when mode is "indentation".
    #[serde(default)]
    pub indentation: Option<IndentationArgs>,
}

/// Read mode selector.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadMode {
    #[default]
    Slice,
    Indentation,
}

/// Arguments for indentation-mode reading.
///
/// Field descriptions match codex `create_read_file_tool()` indentation_properties.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct IndentationArgs {
    /// Anchor line to center the indentation lookup on (defaults to offset).
    #[serde(default)]
    pub anchor_line: Option<usize>,

    /// How many parent indentation levels (smaller indents) to include.
    #[serde(default = "defaults::max_levels")]
    pub max_levels: usize,

    /// When true, include additional blocks that share the anchor indentation.
    #[serde(
        default = "defaults::include_siblings",
        deserialize_with = "crate::types::schema::deserialize_lenient_bool"
    )]
    pub include_siblings: bool,

    /// Include doc comments or attributes directly above the selected block.
    #[serde(
        default = "defaults::include_header",
        deserialize_with = "crate::types::schema::deserialize_lenient_bool"
    )]
    pub include_header: bool,

    /// Hard cap on the number of lines returned when using indentation mode.
    #[serde(default)]
    pub max_lines: Option<usize>,
}

mod defaults {
    pub fn offset() -> usize {
        1
    }
    pub fn limit() -> usize {
        // Whole files by default; `MAX_READ_BYTES` is the practical bound.
        20_000
    }
    pub fn max_levels() -> usize {
        0
    }
    pub fn include_siblings() -> bool {
        false
    }
    pub fn include_header() -> bool {
        true
    }
}

impl Default for IndentationArgs {
    fn default() -> Self {
        Self {
            anchor_line: None,
            max_levels: defaults::max_levels(),
            include_siblings: defaults::include_siblings(),
            include_header: defaults::include_header(),
            max_lines: None,
        }
    }
}

// ─── Tool ────────────────────────────────────────────────────────────

/// Codex read_file tool — reads files in the codex `L{n}: {content}` format.
#[derive(Debug, Default)]
pub struct CodexReadFileTool;

// ─── Tests ───────────────────────────────────────────────────────────

impl crate::types::tool_metadata::ToolMetadata for CodexReadFileTool {
    fn lock_path_param(&self) -> Option<&'static str> {
        Some("file_path")
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::Codex
    }

    fn description_template(&self) -> &str {
        DESCRIPTION
    }

    fn requires_expr(&self) -> Expr<crate::types::requirements::ToolRequirement> {
        Expr::True
    }
}

impl fuigo_tool_runtime::Tool for CodexReadFileTool {
    type Args = CodexReadFileInput;
    type Output = ReadFileOutput;

    fn id(&self) -> fuigo_tool_protocol::ToolId {
        fuigo_tool_protocol::ToolId::new("read_file").expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &::fuigo_tool_runtime::ListToolsContext,
    ) -> fuigo_tool_types::ToolDescription {
        fuigo_tool_types::ToolDescription::new(
            "read_file",
            crate::types::tool_metadata::ToolMetadata::sanitized_description_template(self),
        )
    }

    fn capabilities(&self) -> fuigo_tool_protocol::ToolCapabilities {
        fuigo_tool_protocol::ToolCapabilities {
            is_read_only: true,
            tool_scope: Some(fuigo_tool_protocol::ToolScope::Read),
            ..Default::default()
        }
    }

    #[tracing::instrument(name = "tool.codex_read_file", skip_all)]
    async fn run(
        &self,
        ctx: fuigo_tool_runtime::ToolCallContext,
        mut input: CodexReadFileInput,
    ) -> Result<ReadFileOutput, fuigo_tool_runtime::ToolError> {
        use crate::types::tool_metadata::shared_resources;
        let resources = shared_resources(&ctx)?;
        // P174: the same plan `read_target_paths` reports to the permission check, so only judged paths are read.
        let entries = planned_entries(&mut input);
        if entries.is_empty() {
            if input.file_path.trim().is_empty() {
                return Ok(ReadFileOutput::FileReadError(
                    "Provide file_path (one file) or files (a list of {path, offset?, limit?}) to read."
                        .to_string(),
                ));
            }
            return read_one(&resources, input, MAX_READ_BYTES).await;
        }
        let count = entries.len();
        let mut remaining = MAX_READ_BYTES;
        let mut content = String::new();
        let mut raw_output = String::new();
        let mut total_lines = 0usize;
        let mut absolute_path: Option<PathBuf> = None;
        let mut unread = Vec::new();
        for entry in entries {
            if remaining == 0 {
                unread.push(entry.path);
                continue;
            }
            let one = CodexReadFileInput {
                file_path: entry.path.clone(),
                files: None,
                offset: entry.offset.unwrap_or_else(defaults::offset),
                limit: entry.limit.unwrap_or_else(defaults::limit),
                mode: ReadMode::Slice,
                indentation: None,
            };
            let output = read_one(&resources, one, remaining).await?;
            let (body, raw, lines, path, used) = match output {
                ReadFileOutput::FileContent(fc) => {
                    // A cut file used up the budget: later files are listed as
                    // unread rather than read into a sliver.
                    let used = if fc.content.contains(READ_CUT_MARKER) {
                        remaining
                    } else {
                        fc.content.len()
                    };
                    let body = if fc.content.is_empty() {
                        "(empty file)".to_string()
                    } else {
                        fc.content
                    };
                    (
                        body,
                        fc.raw_output,
                        fc.total_lines,
                        Some(fc.absolute_path),
                        used,
                    )
                }
                // The first line no longer fits what earlier files left of the
                // budget: defer the file to another call instead of reporting
                // it as an oversized line.
                ReadFileOutput::FileTooLarge(_) if remaining < MAX_READ_BYTES => {
                    unread.push(entry.path);
                    continue;
                }
                ReadFileOutput::FileNotFound(msg)
                | ReadFileOutput::IsADirectory(msg)
                | ReadFileOutput::PermissionDenied(msg)
                | ReadFileOutput::FileTooLarge(msg)
                | ReadFileOutput::FileReadError(msg)
                | ReadFileOutput::ImageSizeError(msg) => (msg, String::new(), 0, None, 0),
                ReadFileOutput::ImageContent(_) | ReadFileOutput::PdfPageImages(_) => (
                    format!(
                        "[{}: images are returned only by a single-file read; call again with just this path]",
                        entry.path
                    ),
                    String::new(),
                    0,
                    None,
                    0,
                ),
            };
            if !content.is_empty() {
                content.push_str("\n\n");
                raw_output.push('\n');
            }
            content.push_str(&format!("==> {} <==\n", entry.path));
            content.push_str(&body);
            raw_output.push_str(&raw);
            total_lines += lines;
            if absolute_path.is_none() {
                absolute_path = path;
            }
            remaining = remaining.saturating_sub(used);
        }
        if !unread.is_empty() {
            content.push_str(&format!(
                "\n\n[{} KB cap reached: {} of {count} files not read: {}. Read them in another call.]",
                MAX_READ_BYTES / 1024,
                unread.len(),
                unread.join(", ")
            ));
        }
        Ok(ReadFileOutput::FileContent(FileContent {
            content,
            content_concise: None,
            absolute_path: absolute_path.unwrap_or_else(|| PathBuf::from("/")),
            offset: None,
            limit: None,
            raw_output,
            total_lines,
            extracted_images: Vec::new(),
        }))
    }
}

/// The entries a multi-file call reads, in order: `file_path` first when it is set, then every non-blank
/// `files[].path`, each `(path, offset, limit)` once. Empty for the single-file form (no non-blank `files`), which
/// reads `file_path` alone. Takes `files` (and `file_path` when it joins the list) out of `input`.
fn planned_entries(input: &mut CodexReadFileInput) -> Vec<CodexReadFileEntry> {
    let mut entries: Vec<CodexReadFileEntry> = input.files.take().unwrap_or_default();
    entries.retain(|e| !e.path.trim().is_empty());
    if entries.is_empty() {
        return entries;
    }
    if !input.file_path.trim().is_empty() {
        entries.insert(
            0,
            CodexReadFileEntry {
                path: std::mem::take(&mut input.file_path),
                offset: Some(input.offset),
                limit: Some(input.limit),
            },
        );
    }
    let mut seen = std::collections::HashSet::new();
    entries.retain(|e| seen.insert((e.path.clone(), e.offset, e.limit)));
    entries
}

/// Every path a call reads, in order, each once (P174): `file_path` for the single-file form, else `file_path` (when
/// set) and every `files[].path`, spelled exactly as the tool opens them. The permission check judges each one as a
/// Read; `run` reads from the same plan, so it reads no other path.
pub fn read_target_paths(input: &CodexReadFileInput) -> Vec<String> {
    let mut input = input.clone();
    let entries = planned_entries(&mut input);
    let paths: Vec<String> = if entries.is_empty() {
        Some(input.file_path)
            .filter(|p| !p.trim().is_empty())
            .into_iter()
            .collect()
    } else {
        entries.into_iter().map(|e| e.path).collect()
    };
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Read one file under `byte_budget` (formatted bytes). A window over the
/// budget is cut at the last whole line that fits and a hint names the next
/// offset; a single line that alone exceeds it is a `FileTooLarge`.
async fn read_one(
    resources: &SharedResources,
    input: CodexReadFileInput,
    byte_budget: usize,
) -> Result<ReadFileOutput, fuigo_tool_runtime::ToolError> {
    {
        // 1. Validate. Codex raises here, but we surface these as a structured
        // `FileReadError` (a model-facing error) instead of a hard `Err`, so
        // otherwise-benign validation failures (empty/short files, relative
        // paths) do not surface as tool-execution failures.
        // `FileReadError` rides the structured-output path and maps cleanly to
        // `ReadFileErrorTypes::FILE_READ_ERROR`.
        if input.offset == 0 {
            return Ok(ReadFileOutput::FileReadError(
                "offset must be a 1-indexed line number".to_string(),
            ));
        }
        if input.limit == 0 {
            return Ok(ReadFileOutput::FileReadError(
                "limit must be greater than zero".to_string(),
            ));
        }
        let path = PathBuf::from(&input.file_path);
        if !path.is_absolute() {
            return Ok(ReadFileOutput::FileReadError(
                "file_path must be an absolute path".to_string(),
            ));
        }

        // P166/S7 parity: `.gitignore` on the logical path and the physical target, as `read_file`.
        if let Some(filter) =
            crate::implementations::fuigo_build::read_file::read_gitignore_filter(resources).await
        {
            let physical = crate::util::fs::try_canonicalize(&path)
                .await
                .unwrap_or_else(|_| path.clone());
            if crate::implementations::fuigo_build::read_file::gitignore_refuses(
                filter,
                path.clone(),
                physical,
            )
            .await
            {
                return Ok(ReadFileOutput::FileReadError(format!(
                    "Error: {} is ignored by .gitignore and cannot be read.",
                    path.display()
                )));
            }
        }

        // 2. Read file via AsyncFileSystem.
        let (fs, versions) = {
            let mut res = resources.lock().await;
            let fs = res.require::<FileSystem>()?.0.clone();
            (fs, res.file_versions())
        };
        let mut file_bytes = match crate::implementations::fuigo_build::read_file::read_tool_source(
            fs.as_ref(),
            &path,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(e) => {
                return Ok(ReadFileOutput::FileReadError(format!(
                    "Failed to read file: {}, {e}",
                    path.display()
                )));
            }
        };

        let source_hash = blake3::hash(&file_bytes);
        // Images, PDFs and binary files take the shared path of the other read tools, never lossy text.
        if let Ok(meta) = read_file::bytes_to_metadata(&file_bytes)
            && meta.is_image()
        {
            if read_file::should_embed_as_conversation_image(&path, &file_bytes, &meta.mime_type) {
                let output = read_file::image_read_output(file_bytes, meta.mime_type).await;
                if matches!(output, ReadFileOutput::ImageContent(_)) {
                    versions.remember(&path, source_hash);
                }
                return Ok(output);
            }
            let Some(svg) = read_file::extract_svg_text(&file_bytes) else {
                return Ok(ReadFileOutput::ImageSizeError(
                    "Could not embed image in conversation: SVG or incomplete PNG preview cannot be sent as an image"
                        .to_string(),
                ));
            };
            file_bytes = svg.into_bytes();
        }
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        if read_file::is_pdf_file(&file_bytes, &extension) {
            // As text, so offset/limit page through it like any other file.
            file_bytes = match read_file::pdf::pdf_cursor_text(file_bytes).await {
                Ok(text) => text.into_bytes(),
                Err(error) => return Ok(ReadFileOutput::FileReadError(error)),
            };
        } else if crate::util::binary::is_binary(&extension, &file_bytes) {
            return Ok(ReadFileOutput::FileReadError(format!(
                "Cannot read binary file: {}",
                path.display()
            )));
        }

        // 3. Branch on mode. Out-of-range / empty-file reads return a structured
        // `FileReadError` (see note above) instead of a hard `Err`.
        let collected = match input.mode {
            ReadMode::Slice => match slice::read_slice(&file_bytes, input.offset, input.limit) {
                Ok(lines) => lines,
                Err(e) => return Ok(ReadFileOutput::FileReadError(e)),
            },
            ReadMode::Indentation => {
                let args = input.indentation.unwrap_or_default();
                let options = indentation::IndentationOptions {
                    anchor_line: args.anchor_line,
                    max_levels: args.max_levels,
                    include_siblings: args.include_siblings,
                    include_header: args.include_header,
                    max_lines: args.max_lines,
                };
                match indentation::read_block(&file_bytes, input.offset, input.limit, options) {
                    Ok(lines) => lines,
                    Err(e) => return Ok(ReadFileOutput::FileReadError(e)),
                }
            }
        };

        // 4. Build formatted output (L{n}: {content} lines joined by \n),
        // cut at the byte budget with a next-offset hint.
        let mut content = collected.join("\n");
        let mut kept_lines = collected.len();
        if content.len() > byte_budget {
            let mut used = 0usize;
            let mut kept = 0usize;
            for line in &collected {
                let cost = line.len() + usize::from(kept > 0);
                if used + cost > byte_budget {
                    break;
                }
                used += cost;
                kept += 1;
            }
            if kept == 0 {
                return Ok(ReadFileOutput::FileTooLarge(format!(
                    "Line {} alone is {} bytes, above the {} KB per-call cap; use a shell tool (e.g. `cut -c`, `jq`) to extract the part you need.",
                    input.offset,
                    content.len(),
                    byte_budget / 1024
                )));
            }
            let last = input.offset + kept - 1;
            content = collected[..kept].join("\n");
            content.push_str(&format!(
                "\n[... truncated at L{last} ({} KB per-call cap); continue with offset={}]",
                byte_budget / 1024,
                last + 1
            ));
            kept_lines = kept;
        }

        // 5. Build raw_output — the unformatted file content for the read
        // range. This matches the fuigo-build ReadFileTool semantics where
        // raw_output is the actual file text without line-number prefixes.
        let raw_output = String::from_utf8_lossy(&file_bytes).into_owned();

        // 6. Compute total lines.
        let total_lines = file_bytes.iter().filter(|&&b| b == b'\n').count()
            + if file_bytes.last() != Some(&b'\n') && !file_bytes.is_empty() {
                1
            } else {
                0
            };

        // 7. Return.
        versions.remember(&path, source_hash);
        Ok(ReadFileOutput::FileContent(FileContent {
            content,
            content_concise: None,
            absolute_path: path,
            offset: Some(input.offset),
            limit: Some(kept_lines.min(input.limit).max(1)),
            raw_output,
            total_lines,
            extracted_images: Vec::new(),
        }))
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::local::LocalFs;
    use crate::notification::types::ToolNotificationHandle;
    use crate::types::resources::{Cwd, NotificationHandle, Resources};
    use crate::types::tool_metadata::test_ctx;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// Set up Resources with real filesystem for tests.
    fn test_resources(cwd: &std::path::Path) -> Resources {
        let mut resources = Resources::new();
        resources.insert(Cwd(cwd.to_path_buf()));
        resources.insert(FileSystem(Arc::new(LocalFs)));
        resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
        resources
    }

    /// Build a runtime `ToolCallContext` with the given shared resources.
    // ── Slice mode tests ─────────────────────────────────────────

    #[tokio::test]
    async fn slice_reads_requested_range() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("test.txt");
        std::fs::write(&file_path, "first\nsecond\nthird\nfourth\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 2,
            limit: 2,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert_eq!(fc.content, "L2: second\nL3: third");
            }
            other => panic!("Expected FileContent, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn slice_offset_exceeds_length_returns_read_error() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("test.txt");
        std::fs::write(&file_path, "one\ntwo\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 100,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        // Out-of-range reads are surfaced as a structured `FileReadError` (a
        // model-facing error), not a hard `Err`.
        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(msg.contains("offset exceeds file length"), "got: {msg}");
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn empty_file_returns_read_error() {
        // An empty file has 0 lines, so the default offset=1 is out of range.
        // Codex treats this as a read error; we surface it as a structured
        // FileReadError instead of a hard Err.
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("empty.txt");
        std::fs::write(&file_path, "").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(msg.contains("offset exceeds file length"), "got: {msg}");
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn slice_reads_non_utf8() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("binary.txt");
        std::fs::write(&file_path, b"\xff\xfe\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert_eq!(fc.content, format!("L1: {}{}", '\u{FFFD}', '\u{FFFD}'));
            }
            other => panic!("Expected FileContent, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn slice_trims_crlf() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("crlf.txt");
        std::fs::write(&file_path, b"hello\r\nworld\r\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert_eq!(fc.content, "L1: hello\nL2: world");
            }
            other => panic!("Expected FileContent, got {:?}", other),
        }
    }

    // ── Indentation mode tests ───────────────────────────────────

    #[tokio::test]
    async fn indentation_mode_captures_block() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("code.py");
        std::fs::write(
            &file_path,
            "def foo():\n    x = 1\n    y = 2\n    return x + y\n\ndef bar():\n    pass\n",
        )
        .unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 2000,
            mode: ReadMode::Indentation,
            indentation: Some(IndentationArgs {
                anchor_line: Some(2),
                max_levels: 1,
                include_siblings: false,
                include_header: true,
                max_lines: None,
            }),
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.content.contains("def foo():"));
                assert!(fc.content.contains("x = 1"));
                assert!(fc.content.contains("y = 2"));
                assert!(fc.content.contains("return x + y"));
            }
            other => panic!("Expected FileContent, got {:?}", other),
        }
    }

    // ── Validation tests ─────────────────────────────────────────

    #[tokio::test]
    async fn indentation_anchor_past_eof_returns_read_error() {
        // Indentation-mode range errors flow through the same read_block match
        // arm as slice mode, so they must also surface as a structured
        // FileReadError rather than a hard Err.
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("code.py");
        std::fs::write(&file_path, "def foo():\n    x = 1\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 2000,
            mode: ReadMode::Indentation,
            indentation: Some(IndentationArgs {
                anchor_line: Some(100),
                max_levels: 0,
                include_siblings: false,
                include_header: true,
                max_lines: None,
            }),
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(
                    msg.contains("anchor_line exceeds file length"),
                    "got: {msg}"
                );
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn validation_offset_zero() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("test.txt");
        std::fs::write(&file_path, "content\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 0,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(
                    msg.contains("offset must be a 1-indexed line number"),
                    "got: {msg}"
                );
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn validation_limit_zero() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("test.txt");
        std::fs::write(&file_path, "content\n").unwrap();

        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 1,
            limit: 0,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(
                    msg.contains("limit must be greater than zero"),
                    "got: {msg}"
                );
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn validation_relative_path() {
        let tmp = TempDir::new().unwrap();
        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: "relative/path.txt".to_string(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(
                    msg.contains("file_path must be an absolute path"),
                    "got: {msg}"
                );
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn file_not_found() {
        let tmp = TempDir::new().unwrap();
        let tool = CodexReadFileTool;
        let shared = test_resources(tmp.path()).into_shared();

        let input = CodexReadFileInput {
            files: None,
            file_path: tmp
                .path()
                .join("nonexistent.txt")
                .to_string_lossy()
                .to_string(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };

        let result = fuigo_tool_runtime::Tool::run(&tool, test_ctx(shared.clone()), input)
            .await
            .unwrap();
        match result {
            ReadFileOutput::FileReadError(msg) => {
                assert!(msg.contains("Failed to read file"));
            }
            other => panic!("Expected FileReadError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn whole_file_by_default_and_multi_file_read() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a.txt");
        let b = tmp.path().join("b.txt");
        // 2100 short lines (~35 KB formatted): over the old 2000-line default, under the byte cap.
        let big: String = (1..=2100).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&a, &big).unwrap();
        std::fs::write(&b, "beta\n").unwrap();
        let shared = test_resources(tmp.path()).into_shared();

        // Default limit covers a 2100-line file (the old 2000 default cut it).
        let single = CodexReadFileInput {
            files: None,
            file_path: a.to_string_lossy().to_string(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared.clone()), single)
            .await
            .unwrap()
        {
            ReadFileOutput::FileContent(fc) => {
                assert!(
                    fc.content.contains("L2100: line 2100"),
                    "whole file expected"
                );
                assert!(!fc.content.contains("truncated"));
            }
            other => panic!("expected FileContent, got {other:?}"),
        }

        let multi = CodexReadFileInput {
            files: Some(vec![
                CodexReadFileEntry {
                    path: a.to_string_lossy().to_string(),
                    offset: Some(2099),
                    limit: None,
                },
                CodexReadFileEntry {
                    path: b.to_string_lossy().to_string(),
                    offset: None,
                    limit: None,
                },
                CodexReadFileEntry {
                    path: tmp.path().join("missing.txt").to_string_lossy().to_string(),
                    offset: None,
                    limit: None,
                },
            ]),
            file_path: String::new(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared.clone()), multi)
            .await
            .unwrap()
        {
            ReadFileOutput::FileContent(fc) => {
                assert!(
                    fc.content.contains(&format!(
                        "==> {} <==\nL2099: line 2099\nL2100: line 2100",
                        a.display()
                    )),
                    "{}",
                    fc.content
                );
                assert!(
                    fc.content
                        .contains(&format!("==> {} <==\nL1: beta", b.display())),
                    "{}",
                    fc.content
                );
                assert!(
                    fc.content.contains("missing.txt")
                        && fc.content.contains("Failed to read file"),
                    "{}",
                    fc.content
                );
                assert_eq!(fc.total_lines, 2100 + 1);
            }
            other => panic!("expected FileContent, got {other:?}"),
        }

        let empty = CodexReadFileInput {
            files: None,
            file_path: String::new(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared), empty)
            .await
            .unwrap()
        {
            ReadFileOutput::FileReadError(msg) => {
                assert!(msg.contains("file_path") && msg.contains("files"))
            }
            other => panic!("expected FileReadError, got {other:?}"),
        }
    }

    /// Three ~30 KB files under the 40 KB budget: the first comes back whole,
    /// the second is cut with a next-offset hint and exhausts the budget, the
    /// third is listed as unread; the whole result stays at about the cap.
    #[tokio::test]
    async fn three_files_at_the_cap_read_whole_then_cut_then_unread() {
        let tmp = TempDir::new().unwrap();
        let thirty_kb: String = (0..300).map(|_| format!("{}\n", "x".repeat(99))).collect();
        let paths: Vec<String> = ["a30.txt", "b30.txt", "c30.txt"]
            .iter()
            .map(|name| {
                let path = tmp.path().join(name);
                std::fs::write(&path, &thirty_kb).unwrap();
                path.to_string_lossy().to_string()
            })
            .collect();
        let shared = test_resources(tmp.path()).into_shared();
        let input = CodexReadFileInput {
            files: Some(
                paths
                    .iter()
                    .map(|p| CodexReadFileEntry {
                        path: p.clone(),
                        offset: None,
                        limit: None,
                    })
                    .collect(),
            ),
            file_path: String::new(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared), input)
            .await
            .unwrap()
        {
            ReadFileOutput::FileContent(fc) => {
                let b_start = fc
                    .content
                    .find(&format!("==> {} <==", paths[1]))
                    .expect("second file header");
                assert!(
                    !fc.content[..b_start].contains("truncated"),
                    "first file fits whole"
                );
                assert!(
                    fc.content[b_start..].contains("[... truncated at L"),
                    "second file is cut: {}",
                    &fc.content[b_start..b_start + 120]
                );
                assert!(
                    !fc.content.contains(&format!("==> {} <==", paths[2])),
                    "third file is not read"
                );
                assert!(
                    fc.content.ends_with(&format!("[40 KB cap reached: 1 of 3 files not read: {}. Read them in another call.]", paths[2])),
                    "{}",
                    &fc.content[fc.content.len() - 200..]
                );
                assert!(
                    fc.content.len() <= MAX_READ_BYTES + 400,
                    "{}",
                    fc.content.len()
                );
            }
            other => panic!("expected FileContent, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn byte_cap_truncates_with_next_offset_and_lists_unread_files() {
        let tmp = TempDir::new().unwrap();
        let line = "x".repeat(99);
        let big: String = (0..600).map(|_| format!("{line}\n")).collect(); // ~60 KB
        let a = tmp.path().join("a.txt");
        let b = tmp.path().join("b.txt");
        std::fs::write(&a, &big).unwrap();
        std::fs::write(&b, "beta\n").unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        let single = CodexReadFileInput {
            files: None,
            file_path: a.to_string_lossy().to_string(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared.clone()), single)
            .await
            .unwrap()
        {
            ReadFileOutput::FileContent(fc) => {
                assert!(
                    fc.content.len() <= MAX_READ_BYTES + 200,
                    "{}",
                    fc.content.len()
                );
                let hint = fc.content.rsplit('\n').next().unwrap();
                assert!(
                    hint.starts_with("[... truncated at L")
                        && hint.contains("continue with offset="),
                    "{hint}"
                );
                let last: usize = hint
                    .split("truncated at L")
                    .nth(1)
                    .unwrap()
                    .split(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(hint.contains(&format!("offset={}", last + 1)));
                assert_eq!(fc.limit, Some(last));
            }
            other => panic!("expected FileContent, got {other:?}"),
        }
        let multi = CodexReadFileInput {
            files: Some(vec![
                CodexReadFileEntry {
                    path: a.to_string_lossy().to_string(),
                    offset: None,
                    limit: None,
                },
                CodexReadFileEntry {
                    path: b.to_string_lossy().to_string(),
                    offset: None,
                    limit: None,
                },
            ]),
            file_path: String::new(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        match fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared), multi)
            .await
            .unwrap()
        {
            ReadFileOutput::FileContent(fc) => {
                assert!(fc.content.contains("[... truncated at L"), "{}", fc.content);
                assert!(
                    fc.content.contains("1 of 2 files not read") && fc.content.contains("b.txt"),
                    "{}",
                    fc.content
                );
            }
            other => panic!("expected FileContent, got {other:?}"),
        }
    }

    /// P174: the permission check judges `read_target_paths`; the tool reads exactly those files, in that order, and
    /// nothing else (a `==> path <==` header per file read).
    #[tokio::test]
    async fn reads_exactly_the_target_paths() {
        let tmp = TempDir::new().unwrap();
        let p = |name: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, format!("{name}\n")).unwrap();
            path.to_string_lossy().to_string()
        };
        let (first, a, b) = (p("first.txt"), p("a.txt"), p("b.txt"));
        let entry = |path: &str| CodexReadFileEntry {
            path: path.to_owned(),
            offset: None,
            limit: None,
        };
        let input = CodexReadFileInput {
            files: Some(vec![entry(&a), entry("  "), entry(&b), entry(&a)]),
            file_path: first.clone(),
            offset: 1,
            limit: defaults::limit(),
            mode: ReadMode::Slice,
            indentation: None,
        };
        let targets = read_target_paths(&input);
        assert_eq!(targets, vec![first.clone(), a.clone(), b.clone()]);
        let shared = test_resources(tmp.path()).into_shared();
        let ReadFileOutput::FileContent(fc) =
            fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared.clone()), input)
                .await
                .unwrap()
        else {
            panic!("expected FileContent");
        };
        let headers: Vec<&str> = fc
            .content
            .lines()
            .filter_map(|line| {
                line.strip_prefix("==> ")
                    .and_then(|l| l.strip_suffix(" <=="))
            })
            .collect();
        assert_eq!(
            headers,
            targets.iter().map(String::as_str).collect::<Vec<_>>()
        );

        // Single-file form: only `file_path`; blank `files` entries add nothing; no path at all reads nothing.
        let single = CodexReadFileInput {
            files: Some(vec![entry(" ")]),
            ..CodexReadFileInput {
                files: None,
                file_path: first.clone(),
                offset: 1,
                limit: defaults::limit(),
                mode: ReadMode::Slice,
                indentation: None,
            }
        };
        assert_eq!(read_target_paths(&single), vec![first]);
        let none = CodexReadFileInput {
            file_path: " ".into(),
            files: Some(vec![entry("")]),
            ..single
        };
        assert!(read_target_paths(&none).is_empty());
    }

    /// The codex read tool denies an ignored LOGICAL path, even when its symlink
    /// resolves outside the repo. Before, it never consulted the gitignore filter at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn codex_read_denies_ignored_logical_path_behind_symlink() {
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("key.txt"), "TOP SECRET\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("secret")).unwrap();
        std::fs::write(repo.path().join("open.txt"), "fine\n").unwrap();
        let canonical = dunce::canonicalize(repo.path()).unwrap();
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&canonical);
        builder.add_line(None, "secret/").unwrap();
        let shared = || {
            let mut resources = test_resources(repo.path());
            resources.insert(crate::types::resources::GitignoreFilter::new(
                builder.build().unwrap(),
                canonical.clone(),
            ));
            resources.insert(crate::types::resources::RespectGitignore(true));
            resources.into_shared()
        };
        let input = |path: std::path::PathBuf| CodexReadFileInput {
            files: None,
            file_path: path.to_string_lossy().into_owned(),
            offset: 1,
            limit: 10,
            mode: ReadMode::Slice,
            indentation: None,
        };
        let denied = fuigo_tool_runtime::Tool::run(
            &CodexReadFileTool,
            test_ctx(shared()),
            input(repo.path().join("secret").join("key.txt")),
        )
        .await
        .unwrap();
        match denied {
            ReadFileOutput::FileReadError(msg) => {
                assert!(msg.contains("ignored by .gitignore"), "{msg}")
            }
            other => panic!("expected the gitignore denial, got {other:?}"),
        }
        let allowed = fuigo_tool_runtime::Tool::run(
            &CodexReadFileTool,
            test_ctx(shared()),
            input(repo.path().join("open.txt")),
        )
        .await
        .unwrap();
        assert!(
            matches!(allowed, ReadFileOutput::FileContent(_)),
            "{allowed:?}"
        );
    }

    async fn read_bytes(name: &str, bytes: &[u8]) -> ReadFileOutput {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join(name);
        std::fs::write(&file, bytes).unwrap();
        let input: CodexReadFileInput =
            serde_json::from_value(serde_json::json!({ "file_path": file })).unwrap();
        let shared = test_resources(tmp.path()).into_shared();
        fuigo_tool_runtime::Tool::run(&CodexReadFileTool, test_ctx(shared), input)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_image_is_returned_as_a_picture() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(64, 48, image::Rgb([200, 30, 30]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let out = read_bytes("picture.png", png.get_ref()).await;
        let ReadFileOutput::ImageContent(image) = out else {
            panic!("expected a picture, got {out:?}");
        };
        assert!(image.mime_type.starts_with("image/"));
    }

    #[tokio::test]
    async fn a_pdf_is_returned_as_text() {
        let out = read_bytes("a.pdf", &read_file::make_test_pdf(&["First", "Second"])).await;
        let ReadFileOutput::FileContent(text) = out else {
            panic!("expected text, got {out:?}");
        };
        assert!(text.content.starts_with("L1: "), "{}", text.content);
        assert!(text.content.contains("First") && text.content.contains("Second"));
    }

    #[tokio::test]
    async fn extracted_pages_use_the_same_offsets_and_limits_as_plain_text() {
        let tmp = TempDir::new().unwrap();
        let pdf = read_file::make_test_pdf(&["First", "Second"]);
        let text = read_file::extract_pdf_plain_text_cursor(pdf.clone()).unwrap();
        let path = tmp.path().join("input.pdf");
        let plain = tmp.path().join("input.txt");
        std::fs::write(&path, pdf).unwrap();
        std::fs::write(&plain, text).unwrap();
        let resources = test_resources(tmp.path()).into_shared();
        let input = |file_path: &std::path::Path| CodexReadFileInput {
            files: None,
            file_path: file_path.to_string_lossy().to_string(),
            offset: 2,
            limit: 3,
            mode: ReadMode::Slice,
            indentation: None,
        };
        let actual = read_one(&resources, input(&path), MAX_READ_BYTES)
            .await
            .unwrap();
        let mut expected = read_one(&resources, input(&plain), MAX_READ_BYTES)
            .await
            .unwrap();
        let ReadFileOutput::FileContent(fc) = &mut expected else {
            panic!("expected line selection");
        };
        fc.absolute_path = path;
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[tokio::test]
    async fn a_binary_file_is_refused() {
        let out = read_bytes("a.bin", &[0u8, 159, 146, 150, 0, 1, 2, 3]).await;
        assert!(
            matches!(&out, ReadFileOutput::FileReadError(m) if m.contains("binary file")),
            "{out:?}"
        );
    }
}
