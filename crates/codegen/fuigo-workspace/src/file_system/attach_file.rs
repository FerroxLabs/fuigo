//! Attaches file content and renders it in the training format
use agent_client_protocol::{BlobResourceContents, EmbeddedResource, EmbeddedResourceResource};
use base64::{Engine as _, engine::general_purpose};
use fuigo_tools::util::truncate::estimate_tokens;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::path::PathBuf;
use tracing::warn;
#[cfg(test)]
mod persistence {
    use std::path::PathBuf;
    pub fn session_dir(_suffix: &str) -> PathBuf {
        super::session_scratch_root()
    }
}
/// Files over this many estimated tokens become a metadata-only stub so the model knows they exist without blowing up the context window.
const MAX_FILE_TOKENS: usize = 5_000;
/// 8-char content hash for dedup and collision avoidance.
fn content_hash(content: &[u8]) -> String {
    format!("{:x}", Sha256::digest(content))[..8].to_string()
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReference {
    pub path: PathBuf,
    /// 1-indexed start line (inclusive)
    pub start_line: Option<usize>,
    /// 1-indexed end line (inclusive)
    pub end_line: Option<usize>,
}
impl FileReference {
    /// Parse a file reference string in the format `@{file_path}`, `@{file_path}:L?{line}` or `@{file_path}:L?{start_line}-L?{end_line}`.
    /// A single `:N` selects line N only.
    pub fn parse(input: &str) -> Option<Self> {
        let re = Regex::new(r"^@?([^@].*?)(?::L?(\d+)(?:-L?(\d+))?)?$").ok()?;
        let caps = re.captures(input)?;
        let path = PathBuf::from(caps.get(1)?.as_str());
        let start_line: Option<usize> = caps.get(2).and_then(|m| m.as_str().parse().ok());
        let end_line: Option<usize> = match caps.get(3) {
            Some(end) => end.as_str().parse().ok(),
            None => start_line,
        };
        Some(Self {
            path,
            start_line,
            end_line,
        })
    }
}
/// When `is_cursor` is true, renders `<code_selection path="..." lines="X-Y">` format.
/// When `is_cursor` is false, renders the original `<file_contents path="..." startLine/endLine/isFullFile>` format.
///
/// Content over [`MAX_FILE_TOKENS`] estimated tokens is replaced by a metadata-only stub so the model still knows the file exists.
pub async fn render_file_reference(file_ref: FileReference, is_cursor: bool) -> Option<String> {
    let bytes = tokio::fs::read(&file_ref.path).await.ok();
    render_file_bytes(&file_ref, bytes, is_cursor)
}

/// [`render_file_reference`] over bytes the caller read (`file_ref.path` is only shown).
pub fn render_file_bytes(
    file_ref: &FileReference,
    bytes: Option<Vec<u8>>,
    is_cursor: bool,
) -> Option<String> {
    let file_content = bytes.and_then(|bytes| String::from_utf8(bytes).ok());
    let path = file_ref.path.to_string_lossy();
    let start_line = file_ref.start_line;
    let end_line = file_ref.end_line;
    file_content
        .map(|file_content| {
            if let (Some(s), Some(e)) = (start_line, end_line)
                && s > e
            {
                return format!(
                    r#"<file_contents path="{path}" startLine="{s}" endLine="{e}" skipped="true" reason="invalid line range: start line {s} is after end line {e}. Use {path}:{e}-{s} instead."/>"#
                );
            }
            let lines: Vec<&str> = file_content.lines().collect();
            let line_offset = start_line.unwrap_or(1);
            let start_idx = (line_offset.saturating_sub(1)).min(lines.len());
            let end_idx = end_line.unwrap_or(lines.len()).min(lines.len());
            let sliced_lines = &lines[start_idx..end_idx];
            let file_content = sliced_lines
                .iter()
                .enumerate()
                .map(|(line_number, content)| {
                    format!("{}→{content}", line_offset + line_number)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let _ = is_cursor;
            let attrs = match (start_line, end_line) {
                (Some(s), Some(e)) => format!(r#"startLine="{}" endLine="{}""#, s, e),
                _ => r#"isFullFile="true""#.to_string(),
            };
            if estimate_tokens(&file_content) > MAX_FILE_TOKENS {
                return too_large_stub(&path, &attrs, estimate_tokens(&file_content));
            }
            format!(
            r#"<file_contents path="{path}" {attrs}>
{file_content}
</file_contents>"#
        )
        })
}
/// A file over this many bytes is over [`MAX_FILE_TOKENS`] whatever its text (a token is estimated at four bytes, and
/// numbering the lines only adds), so a whole-file mention of it is stubbed from its size, before it is read.
const MAX_WHOLE_FILE_BYTES: u64 = MAX_FILE_TOKENS as u64 * 8;

fn too_large_stub(path: &str, attrs: &str, tokens: usize) -> String {
    format!(
        r#"<file_contents path="{path}" {attrs} skipped="true" reason="file too large (~{tokens} estimated tokens, limit {MAX_FILE_TOKENS}). Use read_file tool to read specific sections."/>"#
    )
}

/// The stub for a whole-file mention of a file `len` bytes long that is too large whatever its content, so it is never
/// read just to be skipped. A line range is read as before.
pub fn oversize_stub(file_ref: &FileReference, len: u64) -> Option<String> {
    if file_ref.start_line.is_some() || len <= MAX_WHOLE_FILE_BYTES {
        return None;
    }
    let tokens = usize::try_from(len / 4).unwrap_or(usize::MAX);
    Some(too_large_stub(
        &file_ref.path.to_string_lossy(),
        r#"isFullFile="true""#,
        tokens,
    ))
}

/// What [`file_identity`] captures: (device, inode) on unix; on Windows an open handle, which `same_file` compares
/// by volume and file index.
#[cfg(unix)]
pub type FileIdentity = (u64, u64);
#[cfg(windows)]
pub type FileIdentity = same_file::Handle;

/// The identity of the entry `path` names, its last component not followed.
#[cfg(unix)]
pub fn file_identity(path: &std::path::Path) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

/// Open the reparse point itself rather than what it points to.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// Lets a directory (a junction's own entry included) open too.
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// The identity of the entry `path` names, its last component not followed.
#[cfg(windows)]
pub fn file_identity(path: &std::path::Path) -> Option<FileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    same_file::Handle::from_file(file).ok()
}

/// `path` opened before it is permission-checked, for [`read_same_file`] after the check: its leaf is not followed, and
/// opening a FIFO does not block.
pub fn open_before_check(path: &std::path::Path) -> Option<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    // The handle names the same entry [`file_identity`] does (a reparse point itself, not followed), so the two agree
    // and a leaf swapped to a link reads nothing (Grok round-4 M).
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // The same flags as [`file_identity`], so a junction opens here as it does there (round-5).
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    // A reparse point that is no link is opened again followed only in [`read_same_file`], after the check, so a
    // denied mention never hydrates a cloud placeholder (round-6 L7).
    options.open(path).ok()
}

/// The bit of a reparse tag that marks a name surrogate (a symlink, a junction, a mount point): a link to another path.
#[cfg(windows)]
const IO_REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;
/// The bytes of `path` opened again followed (through a reparse point's filter), only while that is still the file
/// `first` holds (round-5 L4). Any other file, a DFS link's target included, reads nothing (round-7 M3: no swap window).
#[cfg(windows)]
fn read_followed(
    path: &std::path::Path,
    first: &same_file::Handle,
    lines: Option<(usize, usize)>,
) -> Option<Vec<u8>> {
    use std::os::windows::fs::OpenOptionsExt;
    let followed = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let second = same_file::Handle::from_file(followed).ok()?;
    if *first != second {
        return None;
    }
    let mut bytes = Vec::new();
    read_lines(second.as_file(), lines, &mut bytes).ok()?;
    Some(bytes)
}

/// The reparse tag of the entry `file` is open on (itself, not followed), when it is a reparse point.
#[cfg(windows)]
fn reparse_tag(file: &std::fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileAttributeTagInfo {
        file_attributes: u32,
        reparse_tag: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut std::ffi::c_void,
            class: i32,
            info: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    const FILE_ATTRIBUTE_TAG_INFO: i32 = 9;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let mut info = FileAttributeTagInfo {
        file_attributes: 0,
        reparse_tag: 0,
    };
    // SAFETY: the handle is open for the call, and `info` is a writable FILE_ATTRIBUTE_TAG_INFO of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ATTRIBUTE_TAG_INFO,
            (&raw mut info).cast(),
            u32::try_from(std::mem::size_of::<FileAttributeTagInfo>()).ok()?,
        )
    };
    (ok != 0 && info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .then_some(info.reparse_tag)
}

/// The bytes of `file` (from [`open_before_check`]), only when it is still the file `path` names now, after the check
/// (see [`file_identity`]): a path swapped since the open (its leaf for a symlink, or a directory on the way) reads
/// nothing. The open handle pins the file, so its identity cannot be reused in between (round-3 R3-5).
pub fn read_same_file(path: &std::path::Path, file: std::fs::File) -> Option<Vec<u8>> {
    read_same_file_lines(path, file, None)
}

/// [`read_same_file`], reading only up to the end line of an inclusive 1-indexed line range when one is given.
pub fn read_same_file_lines(
    path: &std::path::Path,
    file: std::fs::File,
    lines: Option<(usize, usize)>,
) -> Option<Vec<u8>> {
    let handle = same_file::Handle::from_file(file).ok()?;
    if !names_same_file(path, &handle) {
        return None;
    }
    // A reparse point that is no link (a cloud placeholder, a deduplicated file) is the file itself: read it through
    // its filter, followed, as 1.0.50 did (round-5 L4, round-6 L7, L9).
    #[cfg(windows)]
    let tag = reparse_tag(handle.as_file());
    #[cfg(windows)]
    if let Some(tag) = tag.filter(|tag| tag & IO_REPARSE_TAG_NAME_SURROGATE == 0) {
        return read_followed(path, &handle, lines);
    }
    let mut bytes = Vec::new();
    let read = read_lines(handle.as_file(), lines, &mut bytes);
    // A placeholder whose tag Windows hides may read nothing through the reparse-point handle: read it followed, if
    // still the same file (round-6 L8); a different file reads nothing, never the empty first read (round-7). A link's
    // own entry (a visible name-surrogate tag) reads nothing.
    #[cfg(windows)]
    if tag.is_none() && (read.is_err() || bytes.is_empty()) {
        return read_followed(path, &handle, lines);
    }
    read.ok()?;
    Some(bytes)
}

/// A longer line ends a ranged read: the range is then over [`MAX_FILE_TOKENS`] anyway, or the line lies before it.
const MAX_RANGED_LINE_BYTES: u64 = MAX_WHOLE_FILE_BYTES;

/// All of `file`, or with `lines` only its lines up to the end line, each before the start line kept as an empty
/// line (so numbering holds) and none read past [`MAX_RANGED_LINE_BYTES`], so a range of a huge file reads little.
fn read_lines(
    file: &std::fs::File,
    lines: Option<(usize, usize)>,
    bytes: &mut Vec<u8>,
) -> std::io::Result<()> {
    use std::io::{BufRead as _, Read as _};
    let Some((start, end)) = lines else {
        let mut file = file;
        return file.read_to_end(bytes).map(|_| ());
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut cut = false;
    for number in 1..=end {
        line.clear();
        let read = (&mut reader)
            .take(MAX_RANGED_LINE_BYTES + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if number < start {
            bytes.push(b'\n');
        } else {
            bytes.extend_from_slice(&line);
        }
        cut = u64::try_from(read).unwrap_or(u64::MAX) > MAX_RANGED_LINE_BYTES;
        if cut {
            break;
        }
    }
    // A line cut short may end inside a character.
    if cut && let Cow::Owned(text) = String::from_utf8_lossy(bytes) {
        *bytes = text.into_bytes();
    }
    Ok(())
}

/// Whether `path` names the file `handle` holds now (see [`file_identity`]).
fn names_same_file(path: &std::path::Path, handle: &same_file::Handle) -> bool {
    let Some(identity) = file_identity(path) else {
        return false;
    };
    #[cfg(unix)]
    let same = (handle.dev(), handle.ino()) == identity;
    #[cfg(windows)]
    let same = *handle == identity;
    same
}

/// The length of `file` (from [`open_before_check`]), only while it is still the file `path` names, as
/// [`read_same_file`] checks: a file swapped since the open tells nothing.
pub fn same_file_len(path: &std::path::Path, file: &std::fs::File) -> Option<u64> {
    let handle = same_file::Handle::from_file(file.try_clone().ok()?).ok()?;
    if !names_same_file(path, &handle) {
        return None;
    }
    // A directory has a size too, but is no file to stub.
    file.metadata()
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.len())
}

const FILE_REGEX: &str = r"^(?:file://)?([^#]+)(?:#L(\d+)-L?(\d+))?$";
/// When `is_cursor` is true, renders `<code_selection>` tags. Otherwise uses `<file_contents>`.
/// Parses URIs in the format: `file://[path]#L[start]-[end]` or `file://[path]#L[start]-L[end]`
///
/// When content exceeds [`MAX_FILE_TOKENS`], the text is written to
/// `~/.fuigo/sessions/{cwd}/{session_id}/pasted/` so the model can `read_file`
/// specific sections instead of receiving the full content inline.
///
/// Binary blob resources are written to `attachments/` and a path hint is returned.
pub async fn render_embedded_resource(
    resource: &EmbeddedResource,
    is_cursor: bool,
) -> Option<String> {
    match &resource.resource {
        EmbeddedResourceResource::TextResourceContents(text_resource)
            if text_resource.mime_type.as_deref() == Some("text/x-diff") =>
        {
            render_diff_resource(text_resource).await
        }
        EmbeddedResourceResource::TextResourceContents(text_resource) => {
            render_text_resource(text_resource, is_cursor).await
        }
        EmbeddedResourceResource::BlobResourceContents(blob) => render_blob_attachment(blob).await,
        _ => None,
    }
}
async fn render_text_resource(
    text_resource: &agent_client_protocol::TextResourceContents,
    is_cursor: bool,
) -> Option<String> {
    let re = Regex::new(FILE_REGEX).ok()?;
    let caps = re.captures(&text_resource.uri)?;
    let path = caps.get(1)?.as_str();
    let start_line: Option<usize> = caps.get(2).and_then(|m| m.as_str().parse().ok());
    let end_line: Option<usize> = caps.get(3).and_then(|m| m.as_str().parse().ok());
    let line_offset = start_line.unwrap_or(1);
    let file_content = text_resource
        .text
        .lines()
        .enumerate()
        .map(|(line_number, content)| format!("{}→{content}", line_offset + line_number))
        .collect::<Vec<_>>()
        .join("\n");
    let attrs = match (start_line, end_line) {
        (Some(s), Some(e)) => format!(r#"startLine="{}" endLine="{}""#, s, e),
        _ => r#"isFullFile="true""#.to_string(),
    };
    let (tag, attrs_str) = ("file_contents", attrs);
    let _ = is_cursor;
    if estimate_tokens(&file_content) > MAX_FILE_TOKENS {
        let dest = write_to_session_subdir(
            "pasted",
            path,
            &fuigo_secrets::at_rest::transform_whole(text_resource.text.as_bytes()),
        )
        .await;
        let display_path = dest
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        return Some(format!(
            r#"<{tag} path="{display_path}" {attrs_str} skipped="true" reason="file too large (~{} estimated tokens, limit {MAX_FILE_TOKENS}). Use read_file tool to read specific sections."/>"#,
            estimate_tokens(&file_content),
        ));
    }
    Some(format!(
        r#"<{tag} path="{path}" {attrs_str}>
{file_content}
</{tag}>"#
    ))
}
/// Render a diff citation as `<diff_contents>`.
///
/// The text is passed through verbatim (no line-number rewriting) since it represents a change, not a file snapshot.
async fn render_diff_resource(
    text_resource: &agent_client_protocol::TextResourceContents,
) -> Option<String> {
    let re = Regex::new(FILE_REGEX).ok()?;
    let caps = re.captures(&text_resource.uri)?;
    let path = caps.get(1)?.as_str();
    let start_line: Option<usize> = caps.get(2).and_then(|m| m.as_str().parse().ok());
    let end_line: Option<usize> = caps.get(3).and_then(|m| m.as_str().parse().ok());
    let mut attrs = Vec::new();
    if let Some(s) = start_line {
        attrs.push(format!(r#"startLine="{s}""#));
    }
    if let Some(e) = end_line {
        attrs.push(format!(r#"endLine="{e}""#));
    }
    let attrs_str = if attrs.is_empty() {
        String::new()
    } else {
        format!(" {}", attrs.join(" "))
    };
    if estimate_tokens(&text_resource.text) > MAX_FILE_TOKENS {
        let dest = write_to_session_subdir(
            "pasted",
            path,
            &fuigo_secrets::at_rest::transform_whole(text_resource.text.as_bytes()),
        )
        .await;
        let display_path = dest
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        return Some(format!(
            r#"<diff_contents path="{display_path}"{attrs_str} skipped="true" reason="diff too large (~{} estimated tokens, limit {MAX_FILE_TOKENS}). Use read_file tool to read specific sections."/>"#,
            estimate_tokens(&text_resource.text),
        ));
    }
    Some(format!(
        r#"<diff_contents path="{path}"{attrs_str}>
{text}
</diff_contents>"#,
        text = text_resource.text,
    ))
}
/// Decode base64 blob, write to `attachments/`, return `<file_contents type="binary">` hint.
async fn render_blob_attachment(blob: &BlobResourceContents) -> Option<String> {
    let raw_name = blob.uri.strip_prefix("file://").unwrap_or(&blob.uri);
    let filename = PathBuf::from(raw_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "attachment".to_string());
    let bytes = match general_purpose::STANDARD.decode(&blob.blob) {
        Ok(b) => b,
        Err(e) => {
            warn!("binary attachment {filename}: base64 decode failed: {e}");
            return None;
        }
    };
    let size = bytes.len();
    let mime = blob
        .mime_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    let dest = write_to_session_subdir("attachments", &filename, &bytes).await?;
    let path = dest.to_string_lossy();
    Some(format!(
        r#"<file_contents type="binary" path="{path}" mime_type="{mime}" size="{size}"/>"#
    ))
}
/// Base directory for Phase-1 session-scoped scratch files; the real session_dir lives in shell persistence.
/// The PID suffix keeps concurrent test processes sharing `/tmp` from colliding on identical content-hash paths or racing each other's cleanup.
fn session_scratch_root() -> PathBuf {
    std::env::temp_dir().join(format!("fuigo-test-sessions-{}", std::process::id()))
}
/// The content-hash prefix in the filename dedups: identical content maps to the same path, different content to a unique path.
async fn write_to_session_subdir(subdir: &str, filename: &str, content: &[u8]) -> Option<PathBuf> {
    let dir = session_scratch_root().join(subdir);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        warn!("failed to create {subdir} directory: {e}");
        return None;
    }
    let basename = PathBuf::from(filename)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| filename.to_string());
    let hash = content_hash(content);
    let dest = dir.join(format!("{hash}-{basename}"));
    if dest.exists() {
        return Some(dest);
    }
    if let Err(e) = tokio::fs::write(&dest, content).await {
        warn!("failed to write to {}: {e}", dest.display());
        return None;
    }
    Some(dest)
}
#[cfg(test)]
mod tests {
    /// Round 3 #9, round-3 R3-5: a file swapped for a symlink after it was opened reads nothing; the same file reads;
    /// a symlink leaf is never opened.
    #[cfg(unix)]
    #[test]
    fn a_swapped_path_reads_nothing() {
        use super::{open_before_check, read_same_file};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ok.txt");
        std::fs::write(&file, "OK").unwrap();
        std::fs::write(dir.path().join("secret"), "SECRET").unwrap();
        let opened = || open_before_check(&file).unwrap();
        assert_eq!(read_same_file(&file, opened()).as_deref(), Some(&b"OK"[..]));
        let before = opened();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), &file).unwrap();
        assert_eq!(read_same_file(&file, before), None);
        assert!(open_before_check(&file).is_none());
    }

    /// Round-3 R3-5: a file unlinked and replaced (so its inode may be reused) after the open reads nothing, and a
    /// FIFO opens without blocking.
    #[cfg(unix)]
    #[test]
    fn a_replaced_file_reads_nothing_and_a_fifo_does_not_block() {
        use super::{open_before_check, read_same_file};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ok.txt");
        std::fs::write(&file, "OK").unwrap();
        let before = open_before_check(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "SECRET").unwrap();
        assert_eq!(read_same_file(&file, before), None);
        let fifo = dir.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(open_before_check(&fifo).is_some());
    }

    /// u50-rm2: a directory swapped mid-path after the open reads nothing. Where the swap cannot happen
    /// at all (an open handle beneath a Windows directory pins it) there is nothing to read wrongly.
    #[test]
    fn a_directory_swapped_mid_path_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("ok.txt");
        std::fs::write(&file, "OK").unwrap();
        let opened = || super::open_before_check(&file).unwrap();
        assert_eq!(
            super::read_same_file(&file, opened()).as_deref(),
            Some(&b"OK"[..])
        );
        let before = opened();
        if std::fs::rename(&sub, dir.path().join("old")).is_err() {
            return;
        }
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(&file, "SECRET").unwrap();
        assert_eq!(super::read_same_file(&file, before), None);
    }

    /// Grok round-4 M: an allowed `@link` (the mention resolves to its target) attaches, because the open and the
    /// identity name the same entry on every platform; the link itself opened as a leaf never reads the target.
    #[test]
    fn a_link_mention_reads_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, "OK").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            // No symlink privilege on this host: nothing to check.
            return;
        }
        let resolved = dunce::canonicalize(&link).unwrap();
        let opened = super::open_before_check(&resolved).unwrap();
        assert_eq!(
            super::read_same_file(&resolved, opened).as_deref(),
            Some(&b"OK"[..])
        );
        let through_leaf =
            super::open_before_check(&link).and_then(|file| super::read_same_file(&link, file));
        assert!(through_leaf.is_none_or(|bytes| bytes != b"OK"));
    }

    use super::*;
    #[test]
    fn test_file_url_regex() {
        let expected = vec![
            (
                "file://Users/alice/first.txt#L10-20",
                "Users/alice/first.txt",
                "10",
                "20",
            ),
            (
                "file://Users/alice/second.txt#L12-L44",
                "Users/alice/second.txt",
                "12",
                "44",
            ),
        ];
        let re = Regex::new(FILE_REGEX).unwrap();
        for (path, expected_path, expected_start, expected_end) in expected {
            let captures = re.captures(path).unwrap();
            assert_eq!(captures.get(1).unwrap().as_str(), expected_path);
            assert_eq!(captures.get(2).unwrap().as_str(), expected_start);
            assert_eq!(captures.get(3).unwrap().as_str(), expected_end);
        }
    }
    #[test]
    fn file_reference_accepts_a_single_line_suffix() {
        let one = FileReference::parse("@src/a.rs:10").unwrap();
        assert_eq!(one.path, PathBuf::from("src/a.rs"));
        assert_eq!((one.start_line, one.end_line), (Some(10), Some(10)));
        let range = FileReference::parse("@src/a.rs:L10-L12").unwrap();
        assert_eq!((range.start_line, range.end_line), (Some(10), Some(12)));
        let none = FileReference::parse("@src/a.rs").unwrap();
        assert_eq!((none.start_line, none.end_line), (None, None));
    }

    #[test]
    fn test_file_path_regex() {
        let path = "/Users/test/019c6024-aef0-7472-89ec-65b62c577c09/prompt_3.txt#L929-L933";
        let re = Regex::new(FILE_REGEX).unwrap();
        let captures = re.captures(path).unwrap();
        assert_eq!(
            captures.get(1).unwrap().as_str(),
            "/Users/test/019c6024-aef0-7472-89ec-65b62c577c09/prompt_3.txt"
        );
        assert_eq!(captures.get(2).unwrap().as_str(), "929");
        assert_eq!(captures.get(3).unwrap().as_str(), "933");
    }
    fn file_reference(
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Option<FileReference> {
        Some(FileReference {
            path: PathBuf::from(path),
            start_line,
            end_line,
        })
    }
    #[test]
    fn test_parse_file_references() {
        let data: Vec<(&str, Option<FileReference>)> = vec![
            ("", None),
            ("@", None),
            ("@@foo", None),
            ("foo", file_reference("foo", None, None)),
            ("@foo", file_reference("foo", None, None)),
            (
                "@Users/test/bar",
                file_reference("Users/test/bar", None, None),
            ),
            (
                "@Users/test/bar:1-12",
                file_reference("Users/test/bar", Some(1), Some(12)),
            ),
            // Absolute path, L prefix on start only
            (
                "@/asdf/asdf/asdf/asdf/asdf:L1-12",
                file_reference("/asdf/asdf/asdf/asdf/asdf", Some(1), Some(12)),
            ),
            // Trailing slash in the path, L prefix on both
            (
                "@ssasdf/asdf/dsa/fsda/f/sdf/:L1-L12",
                file_reference("ssasdf/asdf/dsa/fsda/f/sdf/", Some(1), Some(12)),
            ),
            // Absolute path without @ prefix
            (
                "/home/user/project/src/main.rs",
                file_reference("/home/user/project/src/main.rs", None, None),
            ),
            // No @ prefix with line range
            (
                "src/lib.rs:10-20",
                file_reference("src/lib.rs", Some(10), Some(20)),
            ),
            // Dots in path and extension, L-prefixed range
            (
                "@my.project/src/file.test.rs:L100-L200",
                file_reference("my.project/src/file.test.rs", Some(100), Some(200)),
            ),
            // Single-line range (start == end)
            ("@foo.rs:L5-L5", file_reference("foo.rs", Some(5), Some(5))),
        ];
        for (input, expected) in data {
            let reference = FileReference::parse(input);
            assert_eq!(reference, expected, "Failed for input: {input:?}");
        }
    }
    #[test]
    fn test_estimate_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcdefgh"), 2);
        assert_eq!(estimate_tokens(&"x".repeat(20_000)), 5_000);
    }
    fn test_info(suffix: &str) -> String {
        format!("test-session-{suffix}")
    }
    #[tokio::test]
    async fn test_render_embedded_resource_large_file_skipped() {
        let large_content = "x".repeat(80).repeat(300);
        let _info = test_info("large-file");
        let resource = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
            agent_client_protocol::TextResourceContents::new(
                large_content.clone(),
                "file:///project/huge.rs",
            ),
        ));
        let rendered = render_embedded_resource(&resource, true).await.unwrap();
        assert!(rendered.contains("skipped=\"true\""));
        assert!(!rendered.contains("xxxxxxxx"));
        assert!(rendered.contains("pasted"));
        assert!(rendered.contains("huge.rs"));
        let hash = content_hash(large_content.as_bytes());
        let expected_path = persistence::session_dir(&_info).join(format!("pasted/{hash}-huge.rs"));
        assert!(
            expected_path.exists(),
            "expected {}",
            expected_path.display()
        );
        let _ = std::fs::remove_file(&expected_path);
    }
    #[tokio::test]
    async fn test_render_embedded_resource_small_file_included() {
        let _info = test_info("small-file");
        let resource = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
            agent_client_protocol::TextResourceContents::new(
                "fn main() {}\n",
                "file:///project/small.rs",
            ),
        ));
        let rendered = render_embedded_resource(&resource, true).await.unwrap();
        assert!(rendered.contains("fn main()"));
        assert!(!rendered.contains("skipped"));
    }
    #[tokio::test]
    async fn test_render_blob_attachment_written_to_disk() {
        use base64::{Engine as _, engine::general_purpose};
        let _info = test_info("blob-write");
        let content = b"fake pdf bytes";
        let encoded = general_purpose::STANDARD.encode(content);
        let resource = EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
            agent_client_protocol::BlobResourceContents::new(encoded.clone(), "file://report.pdf")
                .mime_type(Some("application/pdf".to_string())),
        ));
        let rendered = render_embedded_resource(&resource, false).await.unwrap();
        assert!(rendered.contains("file_contents"), "got: {rendered}");
        assert!(rendered.contains(r#"type="binary""#), "got: {rendered}");
        assert!(rendered.contains("report.pdf"), "got: {rendered}");
        assert!(rendered.contains("application/pdf"), "got: {rendered}");
        assert!(
            rendered.contains(&content.len().to_string()),
            "got: {rendered}"
        );
        assert!(
            !rendered.contains(&encoded),
            "blob leaked into hint: {rendered}"
        );
        let hash = content_hash(content);
        let expected =
            persistence::session_dir(&_info).join(format!("attachments/{hash}-report.pdf"));
        assert!(
            expected.exists(),
            "attachment not written to disk at {}",
            expected.display()
        );
        assert_eq!(std::fs::read(&expected).unwrap(), content);
        let _ = std::fs::remove_file(&expected);
    }
    #[tokio::test]
    async fn test_render_blob_attachment_bad_base64_returns_none() {
        let _info = test_info("blob-bad-b64");
        let resource = EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
            agent_client_protocol::BlobResourceContents::new(
                "!!! not valid base64 !!!",
                "file://bad.pdf",
            ),
        ));
        let result = render_embedded_resource(&resource, false).await;
        assert!(
            result.is_none(),
            "expected None for bad base64, got: {result:?}"
        );
    }
    fn diff_resource(uri: &str, text: &str) -> EmbeddedResource {
        EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
            agent_client_protocol::TextResourceContents::new(text, uri)
                .mime_type(Some("text/x-diff".to_string())),
        ))
    }
    #[tokio::test]
    async fn test_render_diff_resource_uses_diff_contents_tag() {
        let _info = test_info("diff-small");
        let resource = diff_resource(
            "file:///project/main.rs#L10-L12",
            "+ new line\n  context\n- old line",
        );
        let rendered = render_embedded_resource(&resource, true).await.unwrap();
        assert!(rendered.contains("<diff_contents"), "got: {rendered}");
        assert!(rendered.contains("</diff_contents>"), "got: {rendered}");
        assert!(
            rendered.contains(r#"path="/project/main.rs""#),
            "got: {rendered}"
        );
        assert!(rendered.contains(r#"startLine="10""#), "got: {rendered}");
        assert!(rendered.contains(r#"endLine="12""#), "got: {rendered}");
        assert!(rendered.contains("+ new line"), "got: {rendered}");
        assert!(rendered.contains("- old line"), "got: {rendered}");
        assert!(!rendered.contains("code_selection"), "got: {rendered}");
    }
    #[tokio::test]
    async fn test_render_diff_resource_without_line_range() {
        let _info = test_info("diff-no-range");
        let resource = diff_resource("file:///project/lib.rs", "  unchanged line");
        let rendered = render_embedded_resource(&resource, true).await.unwrap();
        assert!(rendered.contains("<diff_contents"), "got: {rendered}");
        assert!(
            rendered.contains(r#"path="/project/lib.rs""#),
            "got: {rendered}"
        );
        assert!(!rendered.contains("startLine"), "got: {rendered}");
        assert!(!rendered.contains("endLine"), "got: {rendered}");
    }
    #[tokio::test]
    async fn test_render_diff_resource_large_skipped() {
        let large_diff = "x".repeat(80).repeat(300);
        let _info = test_info("diff-large");
        let resource = diff_resource("file:///project/big.rs#L1-L999", &large_diff);
        let rendered = render_embedded_resource(&resource, true).await.unwrap();
        assert!(rendered.contains("<diff_contents"), "got: {rendered}");
        assert!(rendered.contains("skipped=\"true\""), "got: {rendered}");
        assert!(
            !rendered.contains("xxxxxxxx"),
            "full content leaked: {rendered}"
        );
        assert!(rendered.contains("pasted"), "got: {rendered}");
        let hash = content_hash(large_diff.as_bytes());
        let expected = persistence::session_dir(&_info).join(format!("pasted/{hash}-big.rs"));
        let _ = std::fs::remove_file(&expected);
    }
    #[tokio::test]
    async fn test_fuigo_render_embedded_resource_uses_file_contents_tag() {
        let _info = test_info("fuigo-text");
        let resource = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
            agent_client_protocol::TextResourceContents::new(
                "const x = 1;\nconst y = 2;\n",
                "file:///project/app.ts#L5-L6",
            ),
        ));
        let rendered = render_embedded_resource(&resource, false).await.unwrap();
        assert!(rendered.contains("<file_contents"), "got: {rendered}");
        assert!(rendered.contains("</file_contents>"), "got: {rendered}");
        assert!(rendered.contains(r#"startLine="5""#), "got: {rendered}");
        assert!(rendered.contains(r#"endLine="6""#), "got: {rendered}");
        assert!(!rendered.contains("code_selection"), "got: {rendered}");
    }
    #[tokio::test]
    async fn test_fuigo_render_embedded_resource_full_file_uses_is_full_file() {
        let _info = test_info("fuigo-full-file");
        let resource = EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
            agent_client_protocol::TextResourceContents::new(
                "fn main() {}\n",
                "file:///project/main.rs",
            ),
        ));
        let rendered = render_embedded_resource(&resource, false).await.unwrap();
        assert!(rendered.contains("<file_contents"), "got: {rendered}");
        assert!(rendered.contains(r#"isFullFile="true""#), "got: {rendered}");
        assert!(!rendered.contains("code_selection"), "got: {rendered}");
    }
    /// A reversed range (`@file.rs:20-10`) explains itself instead of panicking, inside the file or past its end.
    #[test]
    fn a_reversed_line_range_is_an_error_not_a_panic() {
        let text: String = (1..=15).map(|n| format!("line {n}\n")).collect();
        for token in ["@file.rs:20-10", "@file.rs:5-3"] {
            let file_ref = FileReference::parse(token).unwrap();
            let rendered = render_file_bytes(&file_ref, Some(text.clone().into_bytes()), false)
                .expect("the mention renders");
            assert!(
                rendered.contains("invalid line range") && !rendered.contains("line 1\n"),
                "{token}: {rendered}"
            );
        }
    }
    /// A ranged read stops at the end line, keeps the lines before the start empty, and stops at an overlong line.
    #[test]
    fn a_ranged_read_stops_at_the_end_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "one\ntwo\nthree\nfour\n").unwrap();
        let read = |lines| read_same_file_lines(&file, open_before_check(&file).unwrap(), lines);
        assert_eq!(read(Some((2, 3))).as_deref(), Some(&b"\ntwo\nthree\n"[..]));
        assert_eq!(
            read(Some((3, 9))).as_deref(),
            Some(&b"\n\nthree\nfour\n"[..])
        );
        assert_eq!(read(None).as_deref(), Some(&b"one\ntwo\nthree\nfour\n"[..]));
        let long = "é".repeat(usize::try_from(MAX_RANGED_LINE_BYTES).unwrap());
        std::fs::write(&file, format!("{long}\nnext\n")).unwrap();
        let bytes = read(Some((1, 2))).unwrap();
        assert!(
            String::from_utf8(bytes.clone()).is_ok(),
            "a cut line stays text"
        );
        assert!(bytes.len() < long.len() && !bytes.ends_with(b"next\n"));
    }
    /// A whole-file mention of a huge file (a sparse 1 GiB file here) is stubbed from the size of the file it opened,
    /// without reading it; a line range of it, or a file under the bound, is read as before.
    #[cfg(unix)]
    #[test]
    fn a_huge_whole_file_mention_is_stubbed_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.log");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let opened = open_before_check(&huge).unwrap();
        let len = same_file_len(&huge, &opened).expect("the opened file is still the path's");
        assert_eq!(len, 1 << 30);
        let whole = FileReference::parse(&format!("@{}", huge.display())).unwrap();
        let stub = oversize_stub(&whole, len).expect("a huge whole-file mention is stubbed");
        assert!(
            stub.contains(r#"skipped="true""#) && stub.contains(r#"isFullFile="true""#),
            "{stub}"
        );
        let ranged = FileReference::parse(&format!("@{}:1-2", huge.display())).unwrap();
        assert_eq!(oversize_stub(&ranged, len), None, "a line range is read");
        assert_eq!(oversize_stub(&whole, MAX_WHOLE_FILE_BYTES), None);
        // Under the bound, the stub decision is still the token count of the text, as before.
        let text = "x".repeat(usize::try_from(MAX_WHOLE_FILE_BYTES).unwrap());
        let rendered = render_file_bytes(&whole, Some(text.into_bytes()), false).unwrap();
        assert!(rendered.contains(r#"skipped="true""#), "{rendered}");
        // A directory, however large, is no file: it gets no size stub.
        let dir_handle = open_before_check(dir.path()).unwrap();
        assert_eq!(same_file_len(dir.path(), &dir_handle), None);
        // A path swapped since the open tells nothing about the file it names now.
        std::fs::remove_file(&huge).unwrap();
        std::fs::write(&huge, "small").unwrap();
        assert_eq!(same_file_len(&huge, &opened), None);
    }
}
