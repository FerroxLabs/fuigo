//! F2 A1 (P-90, L-265): a per-server cache of the last `tools/list`, so a session can register a server's tools
//! before its handshake finishes.
//!
//! * **Where.** `$FUIGO_HOME/mcp/tool-cache/<sha256(approval key)[..32]>.json`, owner-only, written atomically.
//! * **Who.** Only covered (MC-03 stamped) launches: the key is the stamp key and `digest` the stamp digest, so a
//!   changed definition is held before it starts and its entry is a miss.
//! * **Seal.** The approvals store holds sha256 of each entry's bytes (`StoreFile.tool_cache`). [`load`] is a miss
//!   unless the bytes it read hash to that seal, so an edited, replaced or hard-linked file only causes a miss.
//! * **A hint, never the truth.** Every session reconciles the cached list with the live one.
//!
//! Every failure is non-fatal: a miss on read, a log line on write.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Entry format version.
pub const TOOL_CACHE_VERSION: u32 = 1;
/// One raw `tools/list` item, re-exported for crates that do not link rmcp.
pub type Tool = rmcp::model::Tool;
/// An encoded entry larger than this is not cached (and a larger file is never read).
pub const MAX_ENTRY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCacheEntry {
    /// [`TOOL_CACHE_VERSION`].
    pub v: u32,
    /// The stamp's `mcpdef.v1` digest when the entry was written.
    pub digest: String,
    /// Display name only; the lookup is by file name.
    pub server: String,
    /// The raw `tools/list` items, as the server published them.
    pub tools: Vec<rmcp::model::Tool>,
    /// `peer_info().instructions`, so cold and warm prompts render the same.
    #[serde(default)]
    pub instructions: Option<String>,
}

/// `$FUIGO_HOME/mcp/tool-cache`.
pub fn cache_dir() -> PathBuf {
    fuigo_config::fuigo_home().join("mcp").join("tool-cache")
}

/// Lowercase hex sha256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The entry file for an approval key: the key holds paths and NULs, so the name is a hash of it.
pub fn entry_path_in(dir: &Path, key: &str) -> PathBuf {
    let hash = sha256_hex(key.as_bytes());
    dir.join(format!("{}.json", hash.get(..32).unwrap_or(&hash)))
}

/// Serialize an entry: its bytes and their sha256 (the seal). `None` when it cannot be encoded or is over
/// [`MAX_ENTRY_BYTES`].
pub fn encode(entry: &ToolCacheEntry) -> Option<(Vec<u8>, String)> {
    let bytes = serde_json::to_vec(entry).ok()?;
    if bytes.len() > MAX_ENTRY_BYTES {
        tracing::info!(
            server = %entry.server,
            bytes = bytes.len(),
            "MCP tool list too large to cache"
        );
        return None;
    }
    let seal = sha256_hex(&bytes);
    Some((bytes, seal))
}

/// [`load_in`] under [`cache_dir`].
pub fn load(key: &str, digest: &str, seal: Option<&str>) -> Option<ToolCacheEntry> {
    load_in(&cache_dir(), key, digest, seal)
}

/// The cached entry for `key`, or `None` (a miss) when: there is no seal, the file is missing, unreadable or over
/// [`MAX_ENTRY_BYTES`], its bytes do not hash to `seal`, it does not parse, its version is not ours, or its digest is
/// not `digest`.
pub fn load_in(dir: &Path, key: &str, digest: &str, seal: Option<&str>) -> Option<ToolCacheEntry> {
    use std::io::Read as _;
    let seal = seal?;
    let path = entry_path_in(dir, key);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // R-144 (3): a FIFO swapped in for the entry must not block the open; non-regular files are misses.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(&path).ok()?;
    if !file.metadata().ok()?.is_file() {
        tracing::info!(path = %path.display(), "MCP tool cache entry is not a regular file; ignored");
        return None;
    }
    let mut bytes = Vec::new();
    // One byte past the cap tells an oversized file apart from one exactly at it.
    if let Err(e) = file
        .take(MAX_ENTRY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
    {
        tracing::debug!(path = %path.display(), error = %e, "MCP tool cache unreadable");
        return None;
    }
    if bytes.len() > MAX_ENTRY_BYTES {
        return None;
    }
    if sha256_hex(&bytes) != seal {
        tracing::info!(path = %path.display(), "MCP tool cache does not match its seal; ignored");
        return None;
    }
    let entry: ToolCacheEntry = serde_json::from_slice(&bytes).ok()?;
    (entry.v == TOOL_CACHE_VERSION && entry.digest == digest).then_some(entry)
}

/// [`write_in`] under [`cache_dir`].
pub fn write(key: &str, bytes: &[u8]) {
    write_in(&cache_dir(), key, bytes);
}

/// Atomically replace `key`'s entry with `bytes` (0600; the directory is created 0700). Errors are logged, never
/// raised: a failed write leaves the previous entry, which its seal then turns into a miss.
pub fn write_in(dir: &Path, key: &str, bytes: &[u8]) {
    if let Err(e) = try_write_in(dir, key, bytes) {
        tracing::warn!(dir = %dir.display(), error = %e, "failed to write MCP tool cache");
    }
}

fn try_write_in(dir: &Path, key: &str, bytes: &[u8]) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    // at-rest: outside-roots tool cache under $FUIGO_HOME/mcp, server-published metadata only
    fuigo_config::fs_atomic::stage_atomically(&entry_path_in(dir, key), bytes, Some(0o600))?
        .commit()
}

/// [`remove_in`] under [`cache_dir`] (`fuigo mcp remove`).
pub fn remove(key: &str) {
    remove_in(&cache_dir(), key);
}

pub fn remove_in(dir: &Path, key: &str) {
    match std::fs::remove_file(entry_path_in(dir, key)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "failed to remove MCP tool cache entry"),
    }
}

/// Whether two tool lists are the same JSON (object key order ignored).
pub fn same_tools(a: &[rmcp::model::Tool], b: &[rmcp::model::Tool]) -> bool {
    match (serde_json::to_value(a), serde_json::to_value(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
#[path = "tool_cache_tests.rs"]
mod tests;
