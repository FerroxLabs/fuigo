#![allow(dead_code)] // Phase 1 internal helpers

use crate::permission::types::EditPolicy;
use fuigo_paths::AbsPathBuf;
use fuigo_sandbox::command::protected::{FileOwner, HeldDir};
use fuigo_tools::util::fuigo_home::fuigo_home;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::HashSet;

const VALIDATED_MCP_SERVER_GRANTS_VERSION: i64 = 1;

/// The most a daemon-owned `permission*.toml` may hold; a longer file is refused like a hostile one.
const MAX_DAEMON_STATE_FILE_BYTES: u64 = 1024 * 1024;

/// How a [`CachedStateStore`] reads and writes its `permission*.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StateFileAccess {
    /// The CLI's own store, read as a plain file, as it always was.
    Plain,
    /// The daemon's store for a folder whose sandbox is on: the file is the daemon's own
    /// ([`FileOwner::Daemon`]), reached from `fuigo_home` through directories held open one by
    /// one ([`HeldDir`]), none a symlink — a command may have planted one — and never a legacy
    /// location. Anything else is refused: the store then reads as empty and writes nothing
    /// (fail closed).
    DaemonOwned { fuigo_home: std::path::PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionState {
    pub edit_policy: EditPolicy,
    pub allow_bash_execute: bool,
    pub allowed_bash_commands: HashSet<String>,
    pub disallowed_bash_commands: HashSet<String>,
    /// Glob patterns the user authored via the "Always allow" pattern editor (e.g. `gh api repos/owner/*`).
    /// Matched as globs, unlike the literal-prefix [`Self::allowed_bash_commands`].
    /// Kept separate so a command grant that happens to contain shell metacharacters is never a wildcard.
    pub allowed_bash_globs: HashSet<String>,
    /// Domains the user has approved for `web_fetch`.
    /// Persisted per project like every other grant in this store (not session-scoped).
    pub allowed_web_fetch_domains: HashSet<String>,
    /// Exact MCP tool names (e.g. `"fuigo_com_notion__notion-fetch"`) the user has granted "always allow" for.
    /// Lookup is exact.
    pub allowed_mcp_tools: HashSet<String>,
    /// Server components of valid qualified MCP IDs (e.g. `"fuigo_com_notion"`) for which the user has granted "always allow" to every tool.
    /// Lookup validates and parses the complete qualified ID before matching.
    pub allowed_mcp_servers: HashSet<String>,
    /// Exact MCP tool names the user has denied with "never allow".
    /// Checked before every MCP grant (deny wins).
    /// Always tool-scoped; there is deliberately no server-scope deny.
    pub disallowed_mcp_tools: HashSet<String>,
    /// Host keys the user has denied for `web_fetch` (lowercased, `www.` kept, never collapsed to a parent domain).
    /// Checked before every web-fetch grant (deny wins); a deny also covers subdomains of the entry.
    pub disallowed_web_fetch_domains: HashSet<String>,
    /// Version proving server-wide grants were minted from validated qualified IDs.
    /// Missing or malformed markers are legacy; future integer versions are preserved.
    #[serde(
        default = "legacy_mcp_server_grants_version",
        deserialize_with = "deserialize_mcp_server_grants_version"
    )]
    pub(crate) validated_mcp_server_grants_version: i64,
    /// Audit S6-F4: per MCP server name, the fingerprint of the definition it had when an "always allow" grant for it
    /// (or one of its tools) was given or last used. A later, different definition under the same name is warned about.
    /// Missing in older files: it is recorded the next time a grant is used or given.
    pub mcp_server_definitions: HashMap<String, String>,
}

fn legacy_mcp_server_grants_version() -> i64 {
    0
}

fn deserialize_mcp_server_grants_version<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = toml::Value::deserialize(deserializer)?;
    Ok(match value.as_integer() {
        Some(version) if version >= 0 => version,
        _ => 0,
    })
}

impl Default for PermissionState {
    fn default() -> Self {
        Self {
            edit_policy: EditPolicy::default(),
            allow_bash_execute: false,
            allowed_bash_commands: HashSet::new(),
            disallowed_bash_commands: HashSet::new(),
            allowed_bash_globs: HashSet::new(),
            allowed_web_fetch_domains: HashSet::new(),
            allowed_mcp_tools: HashSet::new(),
            allowed_mcp_servers: HashSet::new(),
            disallowed_mcp_tools: HashSet::new(),
            disallowed_web_fetch_domains: HashSet::new(),
            validated_mcp_server_grants_version: VALIDATED_MCP_SERVER_GRANTS_VERSION,
            mcp_server_definitions: HashMap::new(),
        }
    }
}

impl PermissionState {
    /// Union `other`'s grants and denies into `self`.
    /// Set-valued fields merge, and so does `allow_bash_execute` (`|=`): it is a persisted blanket *grant*, additive until an explicit reset.
    /// Scalar policy fields keep `self`'s values; the in-memory session is authoritative for them.
    /// `edit_policy` is migrated to `Ask` at manager startup regardless.
    /// Denies persist like grants: an accepted "never allow" holds repo-wide until [`replace_state_on_disk`], the non-merging reset path.
    /// Nothing removed only in one session's memory can win a merge.
    ///
    /// Exhaustive destructure: adding a `PermissionState` field breaks this fn until the merge decision for it is made explicitly.
    pub(crate) fn merge_grants_from(&mut self, other: PermissionState) {
        let PermissionState {
            edit_policy: _,
            allow_bash_execute,
            allowed_bash_commands,
            disallowed_bash_commands,
            allowed_bash_globs,
            allowed_web_fetch_domains,
            allowed_mcp_tools,
            allowed_mcp_servers,
            disallowed_mcp_tools,
            disallowed_web_fetch_domains,
            validated_mcp_server_grants_version: _,
            mcp_server_definitions,
        } = other;
        self.allow_bash_execute |= allow_bash_execute;
        self.allowed_bash_commands.extend(allowed_bash_commands);
        self.disallowed_bash_commands
            .extend(disallowed_bash_commands);
        self.allowed_bash_globs.extend(allowed_bash_globs);
        self.allowed_web_fetch_domains
            .extend(allowed_web_fetch_domains);
        self.allowed_mcp_tools.extend(allowed_mcp_tools);
        self.allowed_mcp_servers.extend(allowed_mcp_servers);
        self.disallowed_mcp_tools.extend(disallowed_mcp_tools);
        self.disallowed_web_fetch_domains
            .extend(disallowed_web_fetch_domains);
        // This session's record of a definition is the newer one.
        for (server, fingerprint) in mcp_server_definitions {
            self.mcp_server_definitions
                .entry(server)
                .or_insert(fingerprint);
        }
    }
}

/// The directory that keys the persistent permission store: grants accepted anywhere inside a git repository apply repo-wide.
/// Keying on the exact cwd would hide a grant accepted at the repo root from a session started in a subdirectory.
/// Root discovery is [`RepoDirChain`], the same resolver folder trust and project-config discovery use, so all three agree on where a project starts.
/// Its home-directory exception applies here too: a dotfiles-style repo at `$HOME` keys per-cwd, not repo-wide.
///
/// Synchronous filesystem work (git discovery and canonicalize): call from the blocking pool via [`resolve_store_dirs`] on the async paths.
fn permission_scope_root(cwd: &AbsPathBuf) -> std::path::PathBuf {
    match fuigo_agent::repo::RepoDirChain::resolve(cwd.as_path()).git_root {
        // git2 workdirs can carry a trailing separator
        // Re-collecting the components drops it so the encoded store key matches the plain spelling of the same directory
        Some(root) => root.components().collect(),
        None => cwd.as_path().to_path_buf(),
    }
}

/// The served folder when `cwd` lies under it and is inside no repository of its own; otherwise
/// `cwd`, which the store resolves to its repo root as before. Both paths are compared canonical
/// (the desktop joins its cwd from the raw home dir; the daemon canonicalizes the root it serves).
/// The probe walks the filesystem, so it runs on the blocking pool; one that did not finish keeps
/// the cwd key. A conversation bound to its own scratch directory beneath the folder a desktop
/// exposes would otherwise key a cwd-scoped store, and an "always" answer would hold for one chat.
pub(crate) async fn grant_dir_for(cwd: &AbsPathBuf, served_root: &std::path::Path) -> AbsPathBuf {
    if cwd.as_path() == served_root {
        return cwd.clone();
    }
    let Ok(root) = AbsPathBuf::new(served_root.to_path_buf()) else {
        return cwd.clone();
    };
    let (probe_cwd, probe_root) = (cwd.clone(), root.clone());
    let under_root_outside_repo = tokio::task::spawn_blocking(move || {
        let canonical = |path: &std::path::Path| {
            dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        };
        canonical(probe_cwd.as_path()).starts_with(canonical(probe_root.as_path()))
            && fuigo_agent::repo::RepoDirChain::resolve(probe_cwd.as_path())
                .git_root
                .is_none()
    })
    .await
    .unwrap_or(false);
    if under_root_outside_repo {
        root
    } else {
        cwd.clone()
    }
}

/// Test-only; production resolves the scope root once in [`resolve_store_dirs`] and derives everything from it.
#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test-only helper: permission state lives in the cwd bucket sessions/<cwd>/ (permission*.toml), one level above any session folder"
)]
fn state_dir_for_cwd(cwd: &AbsPathBuf) -> std::path::PathBuf {
    fuigo_config::sessions_cwd_dir(&fuigo_paths::path_key(&permission_scope_root(cwd)))
}

/// The store location from before repo-root keying (keyed on the exact cwd), when it differs from the resolved repo-root store `dir`.
/// Read-only migration source: grants saved by older builds in a subdirectory still load until the repo-root store exists.
/// The next persist carries them into it.
#[allow(
    clippy::disallowed_methods,
    reason = "read-only migration source: the pre-repo-root permission store in the cwd bucket sessions/<cwd>/, never inside a session folder"
)]
fn legacy_state_dir_in(
    fuigo_home: &std::path::Path,
    cwd: &AbsPathBuf,
    dir: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let legacy = fuigo_config::sessions_cwd_dir_in(fuigo_home, &cwd.key());
    (legacy != dir).then_some(legacy)
}

/// Both store locations for `cwd`, resolved once per call on the blocking pool.
/// Root discovery walks the filesystem and, on the persist path, `ensure` creates and chmods the sessions dir.
/// None of that belongs on the async worker.
/// Falls back to exact-cwd keying if the blocking task dies.
struct StoreDirs {
    dir: std::path::PathBuf,
    legacy_dir: Option<std::path::PathBuf>,
}

async fn resolve_store_dirs(cwd: &AbsPathBuf, ensure: bool) -> StoreDirs {
    resolve_store_dirs_in(fuigo_config::fuigo_home(), cwd, ensure).await
}

/// [`resolve_store_dirs`] under an explicit fuigo home, for a holder that resolved the home once
/// and injects it (the per-folder sandbox).
#[allow(
    clippy::disallowed_methods,
    reason = "permission state files (permission*.toml) in the cwd bucket sessions/<repo-root>/; creates only the sessions root and that bucket, never a session folder"
)]
async fn resolve_store_dirs_in(
    fuigo_home: std::path::PathBuf,
    cwd: &AbsPathBuf,
    ensure: bool,
) -> StoreDirs {
    let cwd = cwd.clone();
    let fallback_dir = fuigo_config::sessions_cwd_dir_in(&fuigo_home, &cwd.key());
    tokio::task::spawn_blocking(move || {
        // Resolve the scope root ONCE: discovery walks the filesystem
        // The store dir, its ensure fallback, and the legacy compare all derive from this single resolution
        let root = fuigo_paths::path_key(&permission_scope_root(&cwd));
        let dir = if ensure && !fuigo_config::session_persistence_disabled() {
            // Canonical creator: tighten the sessions root this write may create
            // Falls back to the computed path (persist_state_to_dir re-creates it owner-only) so a failed ensure still gets a write
            fuigo_config::ensure_sessions_cwd_dir_in(&fuigo_home, &root).unwrap_or_else(|e| {
                tracing::warn!(?e, "failed ensuring sessions cwd dir for permission state");
                fuigo_config::sessions_cwd_dir_in(&fuigo_home, &root)
            })
        } else {
            fuigo_config::sessions_cwd_dir_in(&fuigo_home, &root)
        };
        StoreDirs {
            legacy_dir: legacy_state_dir_in(&fuigo_home, &cwd, &dir),
            dir,
        }
    })
    .await
    .unwrap_or(StoreDirs {
        dir: fallback_dir,
        legacy_dir: None,
    })
}

fn sanitize_client_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn state_file_path(dir: &std::path::Path, client_identifier: Option<&str>) -> std::path::PathBuf {
    match client_identifier {
        Some(id) => dir.join(format!("permission_{}.toml", sanitize_client_id(id))),
        None => dir.join("permission.toml"),
    }
}

async fn try_load_state_with_writer<F>(path: &std::path::Path, writer: F) -> Option<PermissionState>
where
    F: FnOnce(&std::path::Path, &str) -> std::io::Result<()> + Send + 'static,
{
    match tokio::fs::read_to_string(path).await {
        Ok(s) => {
            let mut state: PermissionState = toml::from_str(&s).unwrap_or_default();
            if state.validated_mcp_server_grants_version < VALIDATED_MCP_SERVER_GRANTS_VERSION {
                state.allowed_mcp_servers.clear();
                state.validated_mcp_server_grants_version = VALIDATED_MCP_SERVER_GRANTS_VERSION;
                tracing::info!(path = %path.display(), "invalidated legacy MCP server grants");
                if let Err(e) = persist_state_to_path_with_writer(path, &state, writer).await {
                    tracing::warn!(?e, path = %path.display(), "failed writing permission state");
                }
            }
            Some(state)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(?e, "failed reading permission state");
            None
        }
    }
}

async fn try_load_state(path: &std::path::Path) -> Option<PermissionState> {
    try_load_state_with_writer(path, |path, contents| {
        fuigo_config::fs_atomic::write_atomically(path, contents, None)
    })
    .await
}

/// The session directory of a daemon-owned `path`, held open from `fuigo_home` down
/// ([`HeldDir`]): each directory the daemon's own and not a symlink, `create` making a missing
/// one owner-only. A refusal is `ErrorKind::InvalidInput`; a missing directory `NotFound`.
fn hold_daemon_dir(
    fuigo_home: &std::path::Path,
    path: &std::path::Path,
    create: bool,
) -> std::io::Result<HeldDir> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no directory", path.display()),
        )
    })?;
    HeldDir::open(fuigo_home, dir, FileOwner::Daemon, create)
}

/// The daemon-owned store's state at `path` ([`StateFileAccess::DaemonOwned`]): read through the
/// held session directory ([`hold_daemon_dir`]), the file opened without following a link and
/// only when a regular file of the daemon's user under [`MAX_DAEMON_STATE_FILE_BYTES`]. `None`
/// when absent or refused — logged — so a planted file grants nothing.
async fn try_load_daemon_owned_state(
    fuigo_home: &std::path::Path,
    path: &std::path::Path,
) -> Option<PermissionState> {
    let (home, file) = (fuigo_home.to_path_buf(), path.to_path_buf());
    let read = tokio::task::spawn_blocking(move || {
        let text = hold_daemon_dir(&home, &file, false)?.read(
            file.file_name().unwrap_or_default(),
            MAX_DAEMON_STATE_FILE_BYTES,
            FileOwner::Daemon,
        )?;
        toml::from_str::<PermissionState>(&text)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    })
    .await
    .map_err(std::io::Error::other);
    match read {
        Ok(Ok(state)) => Some(state),
        Ok(Err(e)) | Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(Err(e)) | Err(e) => {
            tracing::warn!(?e, path = %path.display(), "daemon-owned permission state refused, not read");
            None
        }
    }
}

async fn load_state_from_dir(
    dir: &std::path::Path,
    client_identifier: Option<&str>,
) -> PermissionState {
    if let Some(id) = client_identifier {
        let per_client = state_file_path(dir, Some(id));
        if let Some(state) = try_load_state(&per_client).await {
            return state;
        }
    }
    try_load_state(&state_file_path(dir, None))
        .await
        .unwrap_or_default()
}

/// Whether `dir` holds a store file this client's load would read: the per-client file or the shared fallback.
/// Mirrors `load_state_from_dir`.
async fn state_dir_has_store(dir: &std::path::Path, client_identifier: Option<&str>) -> bool {
    // Fail closed: an IO error must count as "store present"
    // Resolving it to absent would reopen the legacy fallback and could re-seed grants a reset cleared
    let present =
        |p: std::path::PathBuf| async move { !matches!(tokio::fs::try_exists(p).await, Ok(false)) };
    if let Some(id) = client_identifier
        && present(state_file_path(dir, Some(id))).await
    {
        return true;
    }
    present(state_file_path(dir, None)).await
}

/// Load with legacy fallback, a fallback seed, never a merge: the exact-cwd legacy store is consulted only while no scope-root store exists.
/// Any root write (a new grant or a reset) supersedes every legacy file, so a reset cannot be undone by a stale legacy file in another subdirectory.
async fn load_state_with_fallback(
    dir: &std::path::Path,
    legacy_dir: Option<&std::path::Path>,
    client_identifier: Option<&str>,
) -> PermissionState {
    if let Some(legacy_dir) = legacy_dir
        && !state_dir_has_store(dir, client_identifier).await
    {
        return load_state_from_dir(legacy_dir, client_identifier).await;
    }
    load_state_from_dir(dir, client_identifier).await
}

pub(crate) async fn load_state_from_disk(
    cwd: &AbsPathBuf,
    client_identifier: Option<&str>,
) -> PermissionState {
    let dirs = resolve_store_dirs(cwd, false).await;
    load_state_with_fallback(&dirs.dir, dirs.legacy_dir.as_deref(), client_identifier).await
}

/// Lets the permission actor pick up a concurrent session's grants.
/// It avoids re-walking the repo root or re-parsing an unchanged store on every request.
pub(crate) struct CachedStateStore {
    dir: std::path::PathBuf,
    legacy_dir: Option<std::path::PathBuf>,
    client_identifier: Option<String>,
    access: StateFileAccess,
    /// `(mtime, len)` at the last read; size pairs with mtime to catch a same-tick write that coarse-granularity filesystems would hide.
    last_sig: Option<(std::time::SystemTime, u64)>,
}

impl CachedStateStore {
    /// The signature is snapshotted BEFORE the content read.
    /// A concurrent persist between the two can only cause a redundant reload later, never leave the cache ahead of the loaded state.
    pub(crate) async fn resolve_and_load(
        cwd: &AbsPathBuf,
        client_identifier: Option<&str>,
    ) -> (Self, PermissionState) {
        let dirs = resolve_store_dirs(cwd, false).await;
        Self::open(dirs, client_identifier, StateFileAccess::Plain).await
    }

    /// [`resolve_and_load`](Self::resolve_and_load) with `access`: under an injected fuigo home
    /// ([`StateFileAccess::DaemonOwned`]), or the process's own ([`StateFileAccess::Plain`]).
    pub(crate) async fn resolve_and_load_with(
        cwd: &AbsPathBuf,
        client_identifier: Option<&str>,
        access: StateFileAccess,
    ) -> (Self, PermissionState) {
        let fuigo_home = match &access {
            StateFileAccess::Plain => fuigo_config::fuigo_home(),
            StateFileAccess::DaemonOwned { fuigo_home } => fuigo_home.clone(),
        };
        let dirs = resolve_store_dirs_in(fuigo_home, cwd, false).await;
        Self::open(dirs, client_identifier, access).await
    }

    async fn open(
        dirs: StoreDirs,
        client_identifier: Option<&str>,
        access: StateFileAccess,
    ) -> (Self, PermissionState) {
        let mut store = CachedStateStore {
            dir: dirs.dir,
            legacy_dir: dirs.legacy_dir,
            client_identifier: client_identifier.map(str::to_owned),
            access,
            last_sig: None,
        };
        store.last_sig = store.current_sig().await;
        let state = store.read().await;
        (store, state)
    }

    pub(crate) fn access(&self) -> &StateFileAccess {
        &self.access
    }

    async fn current_sig(&self) -> Option<(std::time::SystemTime, u64)> {
        let path = state_file_path(&self.dir, self.client_identifier.as_deref());
        // The daemon's own file is signed as the path itself: a link planted over it is a change
        let meta = match self.access {
            StateFileAccess::Plain => tokio::fs::metadata(path).await.ok()?,
            StateFileAccess::DaemonOwned { .. } => tokio::fs::symlink_metadata(path).await.ok()?,
        };
        Some((meta.modified().ok()?, meta.len()))
    }

    async fn read(&self) -> PermissionState {
        match &self.access {
            StateFileAccess::Plain => {
                load_state_with_fallback(
                    &self.dir,
                    self.legacy_dir.as_deref(),
                    self.client_identifier.as_deref(),
                )
                .await
            }
            // Per-client and legacy files are the CLI's: the daemon's store has one file
            StateFileAccess::DaemonOwned { fuigo_home } => {
                try_load_daemon_owned_state(fuigo_home, &state_file_path(&self.dir, None))
                    .await
                    .unwrap_or_default()
            }
        }
    }

    /// Write `state` back as this store reads it: merged with what is on disk for the CLI's
    /// store ([`persist_state`]); for a daemon-owned store, into its one file through the held
    /// session directory ([`hold_daemon_dir`]), created owner-only, replaced in that handle so a
    /// link at the name is never written through — and not at all when the hold refuses: a grant
    /// is then kept for the session only, logged.
    pub(crate) async fn persist(&self, cwd: &AbsPathBuf, state: &PermissionState) {
        let StateFileAccess::DaemonOwned { fuigo_home } = &self.access else {
            return persist_state(cwd, state, self.client_identifier.as_deref()).await;
        };
        let path = state_file_path(&self.dir, None);
        let mut merged = state.clone();
        if let Some(on_disk) = try_load_daemon_owned_state(fuigo_home, &path).await {
            merged.merge_grants_from(on_disk);
        }
        let home = fuigo_home.clone();
        let result = persist_state_to_path_with_writer(&path, &merged, move |path, contents| {
            hold_daemon_dir(&home, path, true)?.replace(
                path.file_name().unwrap_or_default(),
                contents,
                FileOwner::Daemon,
            )
        })
        .await;
        if let Err(e) = result {
            tracing::warn!(?e, path = %path.display(), "daemon-owned permission state not written");
        }
    }

    /// Grants on disk when the file signature changed since the last read, else `None`; an unchanged store costs only the `stat`.
    pub(crate) async fn reload_if_changed(&mut self) -> Option<PermissionState> {
        let sig = self.current_sig().await;
        if sig == self.last_sig {
            return None;
        }
        self.last_sig = sig;
        Some(self.read().await)
    }
}

async fn persist_state_to_path_with_writer<F>(
    path: &std::path::Path,
    state: &PermissionState,
    writer: F,
) -> std::io::Result<()>
where
    F: FnOnce(&std::path::Path, &str) -> std::io::Result<()> + Send + 'static,
{
    // F12: every permission-state write (an AllowAlways grant, a reset, the legacy migrations) funnels here; with session
    // persistence off the state stays in memory for this process and `<fuigo_home>/sessions` is not touched.
    if fuigo_config::session_persistence_disabled() {
        return Ok(());
    }
    let contents = toml::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || writer(&path, &contents))
        .await
        .map_err(std::io::Error::other)?
}

async fn persist_state_to_dir(
    dir: &std::path::Path,
    state: &PermissionState,
    client_identifier: Option<&str>,
) {
    let path = state_file_path(dir, client_identifier);
    let dir = dir.to_path_buf();
    // Owner-only dir creation runs inside the writer's spawn_blocking
    // FUIGO_HOME may sit on a slow filesystem, so no blocking fs work on the async worker
    let result = persist_state_to_path_with_writer(&path, state, move |path, contents| {
        fuigo_config::create_dir_all_owner_only(&dir)?;
        // The session's permission grants: owner-only like the other session files (P150, S14).
        fuigo_config::fs_atomic::write_atomically(path, contents, Some(0o600))
    })
    .await;
    if let Err(e) = result {
        tracing::warn!(?e, path = %path.display(), "failed persisting permission state");
    }
}

/// Merge-on-write: a concurrent session in the same project may have persisted new grants since this actor loaded its snapshot at spawn.
/// A whole-file replace would silently erase them (last-writer-wins); union the on-disk grants back in before writing.
/// Not a lock (the read-modify-write race window remains): it turns "other session's grants always lost" into "lost only on a same-instant write".
async fn persist_state_merging_to_dir(
    dir: &std::path::Path,
    state: &PermissionState,
    client_identifier: Option<&str>,
) {
    let mut merged = state.clone();
    if let Some(on_disk) = try_load_state(&state_file_path(dir, client_identifier)).await {
        merged.merge_grants_from(on_disk);
    }
    persist_state_to_dir(dir, &merged, client_identifier).await
}

pub(crate) async fn persist_state(
    cwd: &AbsPathBuf,
    state: &PermissionState,
    client_identifier: Option<&str>,
) {
    let dirs = resolve_store_dirs(cwd, true).await;
    persist_state_merging_to_dir(&dirs.dir, state, client_identifier).await
}

/// Replace the on-disk state without merging: this is the reset path, where the whole point is discarding grants.
/// Writing the scope-root store also ends the legacy fallback for every subdirectory of the repository (see [`load_state_with_fallback`]).
/// So no legacy cleanup is needed.
pub(crate) async fn replace_state_on_disk(
    cwd: &AbsPathBuf,
    state: &PermissionState,
    client_identifier: Option<&str>,
) {
    let dirs = resolve_store_dirs(cwd, true).await;
    persist_state_to_dir(&dirs.dir, state, client_identifier).await;
}

pub async fn cleanup_stale_permission_state(max_age: std::time::Duration) {
    // F12: as the session TTL sweep, a run without session persistence neither stores nor removes.
    if fuigo_config::session_persistence_disabled() {
        return;
    }
    let sessions_dir = fuigo_config::sessions_root();
    let Ok(mut entries) = tokio::fs::read_dir(&sessions_dir).await else {
        return;
    };
    while let Ok(Some(session_entry)) = entries.next_entry().await {
        let Ok(ft) = session_entry.file_type().await else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let session_dir = session_entry.path();
        let Ok(mut files) = tokio::fs::read_dir(&session_dir).await else {
            continue;
        };
        while let Ok(Some(file_entry)) = files.next_entry().await {
            let path = file_entry.path();
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !file_name.starts_with("permission") || !file_name.ends_with(".toml") {
                continue;
            }
            if let Ok(metadata) = tokio::fs::metadata(&path).await
                && let Ok(modified) = metadata.modified()
                && let Ok(age) = modified.elapsed()
                && age > max_age
            {
                tracing::debug!(path = %path.display(), "removing stale permission state");
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    // ── PermissionState serialization roundtrip tests ─────────────

    #[test]
    fn default_state_serialization() {
        let state = PermissionState::default();
        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();
        assert!(!restored.allow_bash_execute);
        assert!(restored.allowed_bash_commands.is_empty());
        assert!(restored.disallowed_bash_commands.is_empty());
        assert_eq!(
            restored.validated_mcp_server_grants_version,
            VALIDATED_MCP_SERVER_GRANTS_VERSION
        );
    }

    #[test]
    fn roundtrip_with_allowed_commands() {
        let mut state = PermissionState::default();
        state.allow_bash_execute = true;
        state.allowed_bash_commands.insert("cargo test".to_string());
        state
            .allowed_bash_commands
            .insert("npm run build".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert!(restored.allow_bash_execute);
        assert!(restored.allowed_bash_commands.contains("cargo test"));
        assert!(restored.allowed_bash_commands.contains("npm run build"));
        assert_eq!(restored.allowed_bash_commands.len(), 2);
    }

    #[test]
    fn roundtrip_with_disallowed_commands() {
        let mut state = PermissionState::default();
        state.disallowed_bash_commands.insert("rm -rf".to_string());
        state
            .disallowed_bash_commands
            .insert("git push --force".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        let denied = &restored.disallowed_bash_commands;
        assert!(denied.contains("rm -rf"));
        assert!(denied.contains("git push --force"));
        assert_eq!(denied.len(), 2);
    }

    /// Audit S6-F4: a store written before definitions were recorded loads with its grants and no definitions; a
    /// recorded definition round-trips.
    #[test]
    fn s6_f4_grant_store_without_definitions_loads_and_definitions_roundtrip() {
        let old: PermissionState = toml::from_str("allowed_mcp_servers = [\"linear\"]\n").unwrap();
        assert!(
            old.allowed_mcp_servers.contains("linear") && old.mcp_server_definitions.is_empty()
        );
        let mut state = PermissionState::default();
        state.allowed_mcp_servers.insert("linear".to_owned());
        state
            .mcp_server_definitions
            .insert("linear".to_owned(), "abc".to_owned());
        let restored: PermissionState =
            toml::from_str(&toml::to_string_pretty(&state).unwrap()).unwrap();
        assert_eq!(
            restored
                .mcp_server_definitions
                .get("linear")
                .map(String::as_str),
            Some("abc")
        );
    }

    /// Pre-deny stores (no `disallowed_mcp_tools` / `disallowed_web_fetch_domains` keys on disk) must load with empty deny sets.
    #[test]
    fn missing_deny_fields_default_empty() {
        let restored: PermissionState = toml::from_str(
            r#"
allowed_mcp_tools = ["linear__list"]
"#,
        )
        .unwrap();
        assert!(restored.allowed_mcp_tools.contains("linear__list"));
        assert!(restored.disallowed_mcp_tools.is_empty());
        assert!(restored.disallowed_web_fetch_domains.is_empty());
    }

    #[test]
    fn roundtrip_with_both_allowed_and_disallowed() {
        let mut state = PermissionState::default();
        state.allow_bash_execute = false;
        state.allowed_bash_commands.insert("cargo test".to_string());
        state.allowed_bash_commands.insert("git status".to_string());
        state
            .disallowed_bash_commands
            .insert("rm -rf /".to_string());
        state.disallowed_bash_commands.insert("curl".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert!(!restored.allow_bash_execute);
        assert_eq!(restored.allowed_bash_commands.len(), 2);
        assert_eq!(restored.disallowed_bash_commands.len(), 2);
        assert!(restored.allowed_bash_commands.contains("cargo test"));
        assert!(restored.disallowed_bash_commands.contains("curl"));
    }

    #[test]
    fn edit_policy_is_persisted() {
        let mut state = PermissionState::default();
        state.edit_policy = EditPolicy::Allow;

        let toml_str = toml::to_string_pretty(&state).unwrap();
        assert!(toml_str.contains("edit_policy"));

        let restored: PermissionState = toml::from_str(&toml_str).unwrap();
        assert_eq!(restored.edit_policy, EditPolicy::Allow);
    }

    #[test]
    fn edit_policy_reject_roundtrip() {
        let mut state = PermissionState::default();
        state.edit_policy = EditPolicy::Reject;

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();
        assert_eq!(restored.edit_policy, EditPolicy::Reject);
    }

    #[test]
    fn missing_edit_policy_defaults_to_ask() {
        let toml_str = r#"allow_bash_execute = false"#;
        let state: PermissionState = toml::from_str(toml_str).unwrap();
        assert_eq!(state.edit_policy, EditPolicy::Ask);
    }

    #[test]
    fn deserialize_from_empty_toml_is_legacy() {
        let state: PermissionState = toml::from_str("").unwrap();
        assert!(!state.allow_bash_execute);
        assert!(state.allowed_bash_commands.is_empty());
        assert!(state.disallowed_bash_commands.is_empty());
        assert_eq!(state.validated_mcp_server_grants_version, 0);
    }

    #[test]
    fn deserialize_partial_toml() {
        let toml_str = r#"allow_bash_execute = true"#;
        let state: PermissionState = toml::from_str(toml_str).unwrap();
        assert!(state.allow_bash_execute);
        assert!(state.allowed_bash_commands.is_empty());
        assert!(state.disallowed_bash_commands.is_empty());
    }

    #[test]
    fn roundtrip_with_allowed_web_fetch_domains() {
        let mut state = PermissionState::default();
        state
            .allowed_web_fetch_domains
            .insert("stackoverflow.com".to_string());
        state
            .allowed_web_fetch_domains
            .insert("custom.example.com".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert_eq!(restored.allowed_web_fetch_domains.len(), 2);
        assert!(
            restored
                .allowed_web_fetch_domains
                .contains("stackoverflow.com")
        );
        assert!(
            restored
                .allowed_web_fetch_domains
                .contains("custom.example.com")
        );
    }

    #[test]
    fn roundtrip_with_allowed_mcp_tools() {
        let mut state = PermissionState::default();
        state
            .allowed_mcp_tools
            .insert("fuigo_com_notion__notion-fetch".to_string());
        state
            .allowed_mcp_tools
            .insert("linear__list_issues".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert_eq!(restored.allowed_mcp_tools.len(), 2);
        assert!(
            restored
                .allowed_mcp_tools
                .contains("fuigo_com_notion__notion-fetch")
        );
        assert!(restored.allowed_mcp_tools.contains("linear__list_issues"));
        assert!(restored.allowed_mcp_servers.is_empty());
    }

    #[test]
    fn roundtrip_with_allowed_mcp_servers() {
        let mut state = PermissionState::default();
        state
            .allowed_mcp_servers
            .insert("fuigo_com_slack".to_string());
        state.allowed_mcp_servers.insert("linear".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert_eq!(restored.allowed_mcp_servers.len(), 2);
        assert!(restored.allowed_mcp_servers.contains("fuigo_com_slack"));
        assert!(restored.allowed_mcp_servers.contains("linear"));
        assert!(restored.allowed_mcp_tools.is_empty());
    }

    #[test]
    fn roundtrip_with_both_mcp_sets() {
        let mut state = PermissionState::default();
        state.allowed_mcp_tools.insert("notion__fetch".to_string());
        state.allowed_mcp_servers.insert("linear".to_string());

        let toml_str = toml::to_string_pretty(&state).unwrap();
        let restored: PermissionState = toml::from_str(&toml_str).unwrap();

        assert_eq!(restored.allowed_mcp_tools.len(), 1);
        assert_eq!(restored.allowed_mcp_servers.len(), 1);
        assert!(restored.allowed_mcp_tools.contains("notion__fetch"));
        assert!(restored.allowed_mcp_servers.contains("linear"));
    }

    #[test]
    fn deserialize_old_state_without_mcp_fields() {
        let toml_str = r#"
allow_bash_execute = true
allowed_bash_commands = ["cargo test"]
allowed_web_fetch_domains = ["github.com"]
"#;
        let state: PermissionState = toml::from_str(toml_str).unwrap();
        assert!(state.allow_bash_execute);
        assert!(state.allowed_bash_commands.contains("cargo test"));
        assert!(state.allowed_web_fetch_domains.contains("github.com"));
        assert!(state.allowed_mcp_tools.is_empty());
        assert!(state.allowed_mcp_servers.is_empty());
        assert_eq!(state.validated_mcp_server_grants_version, 0);
    }

    #[test]
    fn malformed_mcp_server_grants_version_is_legacy() {
        for marker in ["-1", "\"invalid\""] {
            let state: PermissionState =
                toml::from_str(&format!("validated_mcp_server_grants_version = {marker}")).unwrap();
            assert_eq!(state.validated_mcp_server_grants_version, 0);
        }
    }

    #[test]
    fn deserialize_unknown_fields_tolerated() {
        // No #[serde(deny_unknown_fields)]: an older binary must still read a state file a newer binary wrote with extra fields
        let toml_str = r#"
allow_bash_execute = false
unknown_field = "should be ignored"
allowed_bash_commands = ["ls"]
"#;
        let state: PermissionState = toml::from_str(toml_str).unwrap();
        assert!(!state.allow_bash_execute);
        assert!(state.allowed_bash_commands.contains("ls"));
        assert!(state.disallowed_bash_commands.is_empty());
    }

    // ── Disk persistence roundtrip tests ─────────────────────────

    async fn write_legacy_mcp_state(path: &std::path::Path) {
        tokio::fs::write(
            path,
            r#"
edit_policy = "reject"
allow_bash_execute = true
allowed_bash_commands = ["cargo test"]
disallowed_bash_commands = ["rm"]
allowed_web_fetch_domains = ["example.com"]
allowed_mcp_tools = ["a__b__c"]
allowed_mcp_servers = ["a"]
"#,
        )
        .await
        .unwrap();
    }

    fn assert_legacy_mcp_state_migrated(state: &PermissionState) {
        assert!(state.allowed_mcp_servers.is_empty());
        assert!(state.allowed_mcp_tools.contains("a__b__c"));
        assert!(state.allow_bash_execute);
        assert!(state.allowed_bash_commands.contains("cargo test"));
        assert!(state.disallowed_bash_commands.contains("rm"));
        assert!(state.allowed_web_fetch_domains.contains("example.com"));
        assert_eq!(state.edit_policy, EditPolicy::Reject);
        assert_eq!(
            state.validated_mcp_server_grants_version,
            VALIDATED_MCP_SERVER_GRANTS_VERSION
        );
    }

    #[tokio::test]
    async fn legacy_shared_mcp_server_grants_migrate_and_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), None);
        write_legacy_mcp_state(&path).await;

        assert_legacy_mcp_state_migrated(&load_state_from_dir(tmp.path(), None).await);
        let rewritten: PermissionState =
            toml::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_legacy_mcp_state_migrated(&rewritten);
    }

    #[tokio::test]
    async fn failed_migration_rewrite_preserves_legacy_file_for_retry() {
        fn fail_write(_: &std::path::Path, _: &str) -> std::io::Result<()> {
            Err(std::io::Error::other("injected write failure"))
        }

        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), None);
        write_legacy_mcp_state(&path).await;
        let legacy_contents = tokio::fs::read_to_string(&path).await.unwrap();

        let in_memory = try_load_state_with_writer(&path, fail_write).await.unwrap();
        assert_legacy_mcp_state_migrated(&in_memory);
        assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            legacy_contents
        );
        let still_legacy: PermissionState = toml::from_str(&legacy_contents).unwrap();
        assert_eq!(still_legacy.validated_mcp_server_grants_version, 0);
        assert!(still_legacy.allowed_mcp_servers.contains("a"));

        assert_legacy_mcp_state_migrated(&try_load_state(&path).await.unwrap());
        let rewritten: PermissionState =
            toml::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_legacy_mcp_state_migrated(&rewritten);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn persist_state_to_dir_creates_owner_only_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions").join("%2Fsome%2Fcwd");

        persist_state_to_dir(&dir, &PermissionState::default(), None).await;

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// P150 (S14; live e2e lane M): the permission state file (`permission_<client>.toml`) is written 0600.
    #[tokio::test]
    #[cfg(unix)]
    async fn p150_persisted_permission_state_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions").join("%2Fsome%2Fcwd");
        persist_state_to_dir(&dir, &PermissionState::default(), Some("fuigo-shell")).await;
        let path = state_file_path(&dir, Some("fuigo-shell"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }

    #[tokio::test]
    async fn current_and_future_mcp_server_grants_are_retained_exactly() {
        for version in [
            VALIDATED_MCP_SERVER_GRANTS_VERSION,
            VALIDATED_MCP_SERVER_GRANTS_VERSION + 1,
            4_294_967_296,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut state = PermissionState::default();
            state.validated_mcp_server_grants_version = version;
            state.allowed_mcp_servers.insert("linear".to_owned());
            persist_state_to_dir(tmp.path(), &state, None).await;

            let loaded = load_state_from_dir(tmp.path(), None).await;
            assert!(loaded.allowed_mcp_servers.contains("linear"));
            assert_eq!(loaded.validated_mcp_server_grants_version, version);
            let persisted: PermissionState = toml::from_str(
                &tokio::fs::read_to_string(state_file_path(tmp.path(), None))
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(persisted.validated_mcp_server_grants_version, version);
        }
    }

    #[tokio::test]
    async fn per_client_legacy_migration_rewrites_only_loaded_file() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = state_file_path(tmp.path(), None);
        let per_client = state_file_path(tmp.path(), Some("desktop"));
        let mut shared_state = PermissionState::default();
        shared_state.allowed_mcp_servers.insert("shared".to_owned());
        persist_state_to_dir(tmp.path(), &shared_state, None).await;
        write_legacy_mcp_state(&per_client).await;

        assert_legacy_mcp_state_migrated(&load_state_from_dir(tmp.path(), Some("desktop")).await);
        let shared_after: PermissionState =
            toml::from_str(&tokio::fs::read_to_string(shared).await.unwrap()).unwrap();
        assert!(shared_after.allowed_mcp_servers.contains("shared"));
        let client_after: PermissionState =
            toml::from_str(&tokio::fs::read_to_string(per_client).await.unwrap()).unwrap();
        assert_legacy_mcp_state_migrated(&client_after);
    }

    #[tokio::test]
    async fn per_client_fallback_migrates_shared_file() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = state_file_path(tmp.path(), None);
        write_legacy_mcp_state(&shared).await;

        assert_legacy_mcp_state_migrated(
            &load_state_from_dir(tmp.path(), Some("missing-client")).await,
        );
        let shared_after: PermissionState =
            toml::from_str(&tokio::fs::read_to_string(shared).await.unwrap()).unwrap();
        assert_legacy_mcp_state_migrated(&shared_after);
        assert!(!state_file_path(tmp.path(), Some("missing-client")).exists());
    }

    #[tokio::test]
    async fn persist_and_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = PermissionState::default();
        state.allow_bash_execute = true;
        state
            .allowed_bash_commands
            .insert("cargo build".to_string());
        state.disallowed_bash_commands.insert("rm -rf".to_string());

        persist_state_to_dir(tmp.path(), &state, None).await;
        let restored = load_state_from_dir(tmp.path(), None).await;
        assert!(restored.allow_bash_execute);
        assert!(restored.allowed_bash_commands.contains("cargo build"));
        assert!(restored.disallowed_bash_commands.contains("rm -rf"));
    }

    #[tokio::test]
    async fn load_missing_file_returns_default() {
        // Simulates load_state_from_disk behavior for a missing file.
        let path = std::path::Path::new("/nonexistent/permission.toml");
        let result = tokio::fs::read_to_string(path).await;
        match result {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let state = PermissionState::default();
                assert!(!state.allow_bash_execute);
            }
            _ => panic!("expected NotFound error"),
        }
    }

    #[tokio::test]
    async fn load_corrupt_file_returns_default() {
        // Simulates load_state_from_disk behavior for corrupt TOML.
        let corrupt = "this is not valid toml {{{{";
        let state: PermissionState = toml::from_str(corrupt).unwrap_or_default();
        assert!(!state.allow_bash_execute);
        assert!(state.allowed_bash_commands.is_empty());
    }

    // ── Per-client state file path tests ──────────────────────────

    #[test]
    fn state_file_path_without_client_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), None);
        assert_eq!(path.file_name().unwrap(), "permission.toml");
    }

    #[test]
    fn state_file_path_with_client_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), Some("vscode-ext"));
        assert_eq!(path.file_name().unwrap(), "permission_vscode-ext.toml");
    }

    #[test]
    fn state_file_path_empty_client_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), Some(""));
        assert_eq!(path.file_name().unwrap(), "permission_.toml");
    }

    #[test]
    fn state_file_path_sanitizes_path_separators() {
        let tmp = tempfile::tempdir().unwrap();
        let path = state_file_path(tmp.path(), Some("foo/bar"));
        assert_eq!(path.file_name().unwrap(), "permission_foo_bar.toml");

        let path = state_file_path(tmp.path(), Some("foo\\bar"));
        assert_eq!(path.file_name().unwrap(), "permission_foo_bar.toml");
    }

    #[test]
    fn sanitize_client_id_prevents_traversal() {
        assert_eq!(sanitize_client_id("foo/../../attack"), "foo_______attack");
        assert_eq!(sanitize_client_id("normal-id"), "normal-id");
        assert_eq!(sanitize_client_id("has\0null"), "has_null");
        assert_eq!(sanitize_client_id("back\\slash"), "back_slash");
    }

    #[tokio::test]
    async fn try_load_state_missing_returns_none() {
        let result = try_load_state(std::path::Path::new("/nonexistent/permission.toml")).await;
        assert!(result.is_none());
    }

    /// The CLI's own store is read as a plain file: a symlinked `permission.toml` and a file
    /// larger than a daemon-owned file may be are both loaded (the daemon's stricter read is
    /// its own, in the sandbox side of the crate).
    #[cfg(unix)]
    #[tokio::test]
    async fn try_load_state_follows_a_symlink_and_reads_a_large_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere.toml");
        let mut planted = PermissionState::default();
        planted.allow_bash_execute = true;
        planted.allowed_bash_commands = (0..60_000).map(|i| format!("cmd-{i:08}")).collect();
        let text = toml::to_string_pretty(&planted).unwrap();
        assert!(text.len() > 1024 * 1024);
        tokio::fs::write(&target, text).await.unwrap();
        let link = state_file_path(tmp.path(), None);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let loaded = try_load_state(&link).await.unwrap();
        assert!(loaded.allow_bash_execute);
        assert_eq!(loaded.allowed_bash_commands.len(), 60_000);
        assert!(
            load_state_from_dir(tmp.path(), None)
                .await
                .allow_bash_execute
        );
    }

    /// The daemon's store for a folder whose sandbox is on reads and writes its one file only
    /// through components below the fuigo home that are the daemon's own and not symlinks: a
    /// session directory a command replaced with a link reads as empty and takes no write, a
    /// linked file too, and the legacy and per-client locations are not consulted — where the
    /// CLI's plain store (the same layout) follows the link, as it always did.
    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_owned_store_reads_and_writes_only_through_unbent_components() {
        let tmp = tempfile::tempdir().unwrap();
        let fuigo_home = tmp.path().join("fuigo-home");
        let dir = fuigo_home.join("sessions").join("enc-cwd");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let mut planted = PermissionState::default();
        planted
            .allowed_web_fetch_domains
            .insert("planted.example".to_owned());
        persist_state_to_dir(&elsewhere, &planted, None).await;
        let mut own = PermissionState::default();
        own.allowed_web_fetch_domains
            .insert("own.example".to_owned());
        persist_state_to_dir(&dir, &own, None).await;
        let daemon_owned = || StateFileAccess::DaemonOwned {
            fuigo_home: fuigo_home.clone(),
        };
        let dirs = || StoreDirs {
            dir: dir.clone(),
            legacy_dir: Some(elsewhere.clone()),
        };
        let cwd = AbsPathBuf::new(dir.clone()).unwrap();
        let domains = |state: &PermissionState| state.allowed_web_fetch_domains.clone();

        let (store, state) = CachedStateStore::open(dirs(), Some("client"), daemon_owned()).await;
        assert_eq!(domains(&own), domains(&state), "its own regular file reads");
        let mut granted = state.clone();
        granted
            .allowed_web_fetch_domains
            .insert("granted.example".to_owned());
        store.persist(&cwd, &granted).await;
        assert_eq!(
            domains(&granted),
            domains(&load_state_from_dir(&dir, None).await),
            "written into its one file, merged"
        );
        assert!(!state_file_path(&dir, Some("client")).exists());

        std::fs::remove_file(state_file_path(&dir, None)).unwrap();
        std::os::unix::fs::symlink(
            state_file_path(&elsewhere, None),
            state_file_path(&dir, None),
        )
        .unwrap();
        let (_, state) = CachedStateStore::open(dirs(), None, daemon_owned()).await;
        assert!(domains(&state).is_empty(), "a linked file reads as empty");
        let (_, state) = CachedStateStore::open(dirs(), None, StateFileAccess::Plain).await;
        assert_eq!(
            domains(&planted),
            domains(&state),
            "the CLI's own store follows the link, as ever"
        );

        std::fs::remove_file(state_file_path(&dir, None)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        let (store, state) = CachedStateStore::open(dirs(), None, daemon_owned()).await;
        assert!(
            domains(&state).is_empty(),
            "a linked session directory reads as empty, not from the legacy location either"
        );
        store.persist(&cwd, &granted).await;
        assert_eq!(
            domains(&planted),
            domains(&load_state_from_dir(&elsewhere, None).await),
            "nothing was written through the link"
        );
        std::fs::remove_file(&dir).unwrap();
        let (store, _) = CachedStateStore::open(dirs(), None, daemon_owned()).await;
        store.persist(&cwd, &granted).await;
        assert_eq!(
            domains(&granted),
            domains(&load_state_from_dir(&dir, None).await),
            "with the link gone the write creates the directory and the file"
        );
        assert!(
            try_load_daemon_owned_state(&fuigo_home, &state_file_path(&elsewhere, None))
                .await
                .is_none(),
            "a file outside the fuigo home is refused"
        );
    }

    #[tokio::test]
    async fn try_load_state_valid_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("permission.toml");
        let mut expected = PermissionState::default();
        expected.allow_bash_execute = true;
        tokio::fs::write(&path, toml::to_string_pretty(&expected).unwrap())
            .await
            .unwrap();
        let state = try_load_state(&path).await.unwrap();
        assert!(state.allow_bash_execute);
        assert_eq!(
            state.validated_mcp_server_grants_version,
            VALIDATED_MCP_SERVER_GRANTS_VERSION
        );
    }

    #[tokio::test]
    async fn per_client_persist_and_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let mut state = PermissionState::default();
        state.allow_bash_execute = true;
        state.allowed_bash_commands.insert("cargo test".to_string());

        persist_state_to_dir(dir, &state, Some("client_a")).await;

        let loaded = load_state_from_dir(dir, Some("client_a")).await;
        assert!(loaded.allow_bash_execute);
        assert!(loaded.allowed_bash_commands.contains("cargo test"));
    }

    #[tokio::test]
    async fn per_client_load_falls_back_to_shared() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let mut shared_state = PermissionState::default();
        shared_state.allow_bash_execute = true;
        shared_state
            .allowed_bash_commands
            .insert("cargo test".to_string());
        persist_state_to_dir(dir, &shared_state, None).await;

        let loaded = load_state_from_dir(dir, Some("new_client")).await;
        assert!(loaded.allow_bash_execute);
        assert!(loaded.allowed_bash_commands.contains("cargo test"));
    }

    #[tokio::test]
    async fn per_client_file_takes_priority_over_shared() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let mut shared_state = PermissionState::default();
        shared_state.allow_bash_execute = true;
        persist_state_to_dir(dir, &shared_state, None).await;

        let mut client_state = PermissionState::default();
        client_state.allow_bash_execute = false;
        client_state
            .allowed_bash_commands
            .insert("npm test".to_string());
        persist_state_to_dir(dir, &client_state, Some("my-client")).await;

        let loaded = load_state_from_dir(dir, Some("my-client")).await;
        assert!(!loaded.allow_bash_execute);
        assert!(loaded.allowed_bash_commands.contains("npm test"));

        let shared_loaded = load_state_from_dir(dir, None).await;
        assert!(shared_loaded.allow_bash_execute);
    }

    #[tokio::test]
    async fn load_none_client_returns_default_when_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = load_state_from_dir(tmp.path(), None).await;
        assert!(!loaded.allow_bash_execute);
        assert!(loaded.allowed_bash_commands.is_empty());
    }

    #[tokio::test]
    async fn per_client_isolation_between_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let mut state_a = PermissionState::default();
        state_a
            .allowed_bash_commands
            .insert("cargo test".to_string());
        persist_state_to_dir(dir, &state_a, Some("client_a")).await;

        let mut state_b = PermissionState::default();
        state_b.allowed_bash_commands.insert("npm test".to_string());
        persist_state_to_dir(dir, &state_b, Some("client_b")).await;

        let loaded_a = load_state_from_dir(dir, Some("client_a")).await;
        assert!(loaded_a.allowed_bash_commands.contains("cargo test"));
        assert!(!loaded_a.allowed_bash_commands.contains("npm test"));

        let loaded_b = load_state_from_dir(dir, Some("client_b")).await;
        assert!(loaded_b.allowed_bash_commands.contains("npm test"));
        assert!(!loaded_b.allowed_bash_commands.contains("cargo test"));
    }

    // ── merge-on-write / concurrent sessions ─────────────────────

    /// Two managers in the same project persist independently; the second write must not erase grants the first one saved (last-writer-wins).
    #[tokio::test]
    async fn persist_merges_grants_already_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let mut session_a = PermissionState::default();
        session_a
            .allowed_bash_commands
            .insert("cargo test".to_string());
        session_a
            .allowed_web_fetch_domains
            .insert("docs.rs".to_string());
        persist_state_merging_to_dir(dir, &session_a, None).await;

        // Session B loaded before A persisted, so its snapshot lacks A's grants.
        let mut session_b = PermissionState::default();
        session_b
            .allowed_bash_commands
            .insert("npm test".to_string());
        persist_state_merging_to_dir(dir, &session_b, None).await;

        let loaded = load_state_from_dir(dir, None).await;
        assert!(loaded.allowed_bash_commands.contains("cargo test"));
        assert!(loaded.allowed_bash_commands.contains("npm test"));
        assert!(loaded.allowed_web_fetch_domains.contains("docs.rs"));
    }

    #[tokio::test]
    async fn legacy_fallback_ends_once_root_store_exists() {
        let root = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();

        let mut old = PermissionState::default();
        old.allowed_bash_commands.insert("cargo test".to_string());
        persist_state_to_dir(legacy.path(), &old, None).await;

        // No root store yet: the legacy store seeds the load.
        let seeded = load_state_with_fallback(root.path(), Some(legacy.path()), None).await;
        assert!(seeded.allowed_bash_commands.contains("cargo test"));

        // A root write (here: a reset) permanently ends the fallback.
        persist_state_to_dir(root.path(), &PermissionState::default(), None).await;
        let after_reset = load_state_with_fallback(root.path(), Some(legacy.path()), None).await;
        assert!(
            after_reset.allowed_bash_commands.is_empty(),
            "legacy grants must not revive once the root store exists"
        );
    }

    #[test]
    fn merge_grants_unions_sets_and_keeps_scalars() {
        let mut a = PermissionState::default();
        a.allowed_bash_commands.insert("cargo test".to_string());
        a.edit_policy = EditPolicy::Ask;

        let mut b = PermissionState::default();
        b.allowed_bash_commands.insert("npm test".to_string());
        b.disallowed_bash_commands.insert("rm -rf".to_string());
        b.allowed_mcp_tools.insert("linear__get_issue".to_string());
        b.allow_bash_execute = true;
        b.edit_policy = EditPolicy::Allow;

        a.merge_grants_from(b);
        assert!(a.allowed_bash_commands.contains("cargo test"));
        assert!(a.allowed_bash_commands.contains("npm test"));
        assert!(a.disallowed_bash_commands.contains("rm -rf"));
        assert!(a.allowed_mcp_tools.contains("linear__get_issue"));
        assert!(a.allow_bash_execute);
        // Scalar policy keeps the in-memory session's value.
        assert_eq!(a.edit_policy, EditPolicy::Ask);
    }

    /// The MCP/domain deny sets merge additively in both directions, like `disallowed_bash_commands`.
    /// A deny persisted by another session survives a merge with this session's state and vice versa.
    #[test]
    fn merge_grants_unions_mcp_and_domain_denies_both_directions() {
        let mut a = PermissionState::default();
        a.disallowed_mcp_tools.insert("linear__delete".to_string());
        a.disallowed_web_fetch_domains
            .insert("tracker.example".to_string());

        let mut b = PermissionState::default();
        b.disallowed_mcp_tools.insert("notion__purge".to_string());
        b.disallowed_web_fetch_domains
            .insert("evil.example".to_string());

        let mut a2 = a.clone();
        a2.merge_grants_from(b.clone());
        assert!(a2.disallowed_mcp_tools.contains("linear__delete"));
        assert!(a2.disallowed_mcp_tools.contains("notion__purge"));
        assert!(a2.disallowed_web_fetch_domains.contains("tracker.example"));
        assert!(a2.disallowed_web_fetch_domains.contains("evil.example"));

        let mut b2 = b;
        b2.merge_grants_from(a);
        assert!(b2.disallowed_mcp_tools.contains("linear__delete"));
        assert!(b2.disallowed_mcp_tools.contains("notion__purge"));
        assert!(b2.disallowed_web_fetch_domains.contains("tracker.example"));
        assert!(b2.disallowed_web_fetch_domains.contains("evil.example"));
    }

    // ── repo-root store keying ───────────────────────────────────

    /// A grant accepted at the repo root must be visible to a session started in a subdirectory of the same repository, and vice versa.
    /// Both key the store to the repository root, not the exact cwd.
    #[test]
    fn scope_root_unifies_repo_subdirectories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        git2::Repository::init(&root).unwrap();
        let sub = root.join("crates/nested");
        std::fs::create_dir_all(&sub).unwrap();

        let root_cwd = AbsPathBuf::new(root.clone()).unwrap();
        let sub_cwd = AbsPathBuf::new(sub).unwrap();
        assert_eq!(permission_scope_root(&root_cwd), root);
        assert_eq!(permission_scope_root(&sub_cwd), root);
        assert_eq!(state_dir_for_cwd(&root_cwd), state_dir_for_cwd(&sub_cwd));
        // The subdirectory keeps a distinct legacy (exact-cwd) location to migrate old grants from; the root has none
        assert!(
            legacy_state_dir_in(
                &fuigo_config::fuigo_home(),
                &sub_cwd,
                &state_dir_for_cwd(&sub_cwd)
            )
            .is_some()
        );
        assert!(
            legacy_state_dir_in(
                &fuigo_config::fuigo_home(),
                &root_cwd,
                &state_dir_for_cwd(&root_cwd)
            )
            .is_none()
        );
    }

    /// Linked worktrees must not share a grant store.
    /// Discovery resolves each worktree to its own `workdir`, so a grant accepted in one never auto-allows in another.
    #[test]
    fn scope_root_is_per_worktree() {
        let main = tempfile::tempdir().unwrap();
        let main_root = dunce::canonicalize(main.path()).unwrap();
        let repo = git2::Repository::init(&main_root).unwrap();
        // Worktree creation requires a commit for HEAD to point at.
        {
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let sig = git2::Signature::now("t", "t@example.com").unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        let wt_parent = tempfile::tempdir().unwrap();
        // Canonicalize BEFORE creation so git2 records the canonical spelling (macOS tempdirs live behind a symlink from /var to /private/var)
        let wt_path = dunce::canonicalize(wt_parent.path()).unwrap().join("wt");
        repo.worktree("wt", &wt_path, None).unwrap();
        let wt_root = wt_path;

        let main_cwd = AbsPathBuf::new(main_root.clone()).unwrap();
        let wt_cwd = AbsPathBuf::new(wt_root.clone()).unwrap();
        assert_eq!(permission_scope_root(&main_cwd), main_root);
        assert_eq!(permission_scope_root(&wt_cwd), wt_root);
        assert_ne!(
            state_dir_for_cwd(&main_cwd),
            state_dir_for_cwd(&wt_cwd),
            "worktrees must keep distinct grant stores"
        );
        // A subdirectory of the worktree still keys to the worktree root.
        let wt_sub = wt_root.join("nested");
        std::fs::create_dir_all(&wt_sub).unwrap();
        assert_eq!(
            permission_scope_root(&AbsPathBuf::new(wt_sub).unwrap()),
            wt_root
        );
    }

    /// Two folders outside any repository whose names differ only in bytes that are not UTF-8 share one lossy
    /// spelling. They must still keep separate grant stores, so "always allow" in one never holds in the other.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn non_utf8_twin_folders_keep_separate_grant_stores() {
        use std::os::unix::ffi::OsStringExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let twin = |name: &[u8]| {
            let dir = tmp.path().join(std::ffi::OsString::from_vec(name.to_vec()));
            std::fs::create_dir(&dir).unwrap();
            AbsPathBuf::new(dir).unwrap()
        };
        let (ff, fe) = (twin(b"a\xffb"), twin(b"a\xfeb"));
        assert_eq!(ff.as_str(), fe.as_str(), "the twins share a lossy spelling");
        let ff_dirs = resolve_store_dirs_in(home.clone(), &ff, false).await;
        let fe_dirs = resolve_store_dirs_in(home.clone(), &fe, false).await;
        assert_ne!(ff_dirs.dir, fe_dirs.dir, "twins must not share grants");
        // Outside a repository the scope root is the folder itself, so neither twin has a legacy store to read.
        assert_eq!(ff_dirs.legacy_dir, None);
        assert_eq!(fe_dirs.legacy_dir, None);
    }

    /// Pin: a UTF-8 folder's grant store key is its plain spelling, exactly as before, so no store moves.
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: compares the permission store's folder path and writes nothing there"
    )]
    #[tokio::test]
    async fn utf8_folder_grant_store_key_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = tmp.path().join("plain dir");
        std::fs::create_dir(&dir).unwrap();
        let cwd = AbsPathBuf::new(dir).unwrap();
        let dirs = resolve_store_dirs_in(home.clone(), &cwd, false).await;
        assert_eq!(
            dirs.dir,
            fuigo_config::sessions_cwd_dir_in(&home, cwd.as_str())
        );
        assert_eq!(dirs.legacy_dir, None);
    }

    /// A legacy (exact-cwd) store seeds the first load, and the next persist carries the seeded grants into the scope-root store.
    /// After that the legacy file is dead even if it later gains new content.
    #[tokio::test]
    async fn legacy_grants_migrate_to_root_store_on_persist() {
        let root = tempfile::tempdir().unwrap();
        let legacy = tempfile::tempdir().unwrap();

        let mut old = PermissionState::default();
        old.allowed_bash_commands.insert("cargo test".to_string());
        persist_state_to_dir(legacy.path(), &old, None).await;

        // First load in the repo-root world: seeded from legacy.
        let seeded = load_state_with_fallback(root.path(), Some(legacy.path()), None).await;
        assert!(seeded.allowed_bash_commands.contains("cargo test"));

        // The session's next persist (a new grant) lands the seeded state in the root store
        let mut session = seeded.clone();
        session.allowed_bash_commands.insert("npm test".to_string());
        persist_state_merging_to_dir(root.path(), &session, None).await;

        let migrated = load_state_with_fallback(root.path(), Some(legacy.path()), None).await;
        assert!(migrated.allowed_bash_commands.contains("cargo test"));
        assert!(migrated.allowed_bash_commands.contains("npm test"));

        // The asserts above would also pass if the loader *merged* legacy in, the resurrection bug that seeding instead of merging avoids
        // So prove legacy is dead: content added to it after migration must not surface
        let mut stale = PermissionState::default();
        stale.allowed_bash_commands.insert("stale".to_string());
        persist_state_to_dir(legacy.path(), &stale, None).await;
        let after = load_state_with_fallback(root.path(), Some(legacy.path()), None).await;
        assert!(!after.allowed_bash_commands.contains("stale"));
    }

    #[test]
    fn scope_root_outside_a_repo_stays_the_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = dunce::canonicalize(tmp.path()).unwrap();
        let cwd = AbsPathBuf::new(dir.clone()).unwrap();
        // Guard: skip if the system temp dir is itself inside a repo.
        if fuigo_agent::repo::RepoDirChain::resolve(&dir)
            .git_root
            .is_none()
        {
            assert_eq!(permission_scope_root(&cwd), dir);
            assert!(
                legacy_state_dir_in(&fuigo_config::fuigo_home(), &cwd, &state_dir_for_cwd(&cwd))
                    .is_none()
            );
        }
    }

    /// Review r1 H3 (F12): with session persistence off, the permission store's writes (the legacy `edit_policy=allow`
    /// load migration, an AllowAlways grant's persist, a reset) and its stale-state janitor create, modify and remove
    /// nothing under `<fuigo_home>/sessions`: neither an old `permission.toml` nor a cold folder's bucket. In a child
    /// process, because the switch is one-way for the process.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: a fixture FUIGO_HOME in a temp dir, walked and seeded by path"
    )]
    fn r1h3_without_session_persistence_permission_state_touches_nothing_under_sessions() {
        fn walk(
            dir: &std::path::Path,
            out: &mut Vec<(
                std::path::PathBuf,
                u64,
                Option<std::time::SystemTime>,
                Vec<u8>,
            )>,
        ) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let bytes = if meta.is_dir() {
                    Vec::new()
                } else {
                    std::fs::read(&path).unwrap_or_default()
                };
                out.push((path.clone(), meta.len(), meta.modified().ok(), bytes));
                if meta.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let snap = |dir: &std::path::Path| {
            let mut out = Vec::new();
            walk(dir, &mut out);
            out.sort();
            out
        };
        if std::env::var_os("R1H3_CHILD").is_some() {
            fuigo_config::disable_session_persistence();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                for cwd in ["R1H3_OLD", "R1H3_COLD"] {
                    let cwd =
                        AbsPathBuf::new(std::path::PathBuf::from(std::env::var(cwd).unwrap()))
                            .unwrap();
                    let (store, mut state) = CachedStateStore::resolve_and_load(&cwd, None).await;
                    if state.edit_policy == EditPolicy::Allow {
                        state.edit_policy = EditPolicy::Ask;
                        persist_state(&cwd, &state, None).await;
                    }
                    state
                        .allowed_web_fetch_domains
                        .insert("always.example".to_owned());
                    store.persist(&cwd, &state).await;
                    replace_state_on_disk(&cwd, &PermissionState::default(), None).await;
                }
                cleanup_stale_permission_state(std::time::Duration::from_secs(60)).await;
            });
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let (old, cold) = (
            tmp.path().join("old-project"),
            tmp.path().join("cold-project"),
        );
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&cold).unwrap();
        let bucket = fuigo_config::sessions_cwd_dir_in(&home, &old.to_string_lossy());
        std::fs::create_dir_all(&bucket).unwrap();
        let file = bucket.join("permission.toml");
        std::fs::write(
            &file,
            "edit_policy = \"allow\"\nvalidated_mcp_server_grants_version = 0\n",
        )
        .unwrap();
        let month_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 24 * 3600);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(month_ago)
            .unwrap();
        let sessions = home.join("sessions");
        let before = snap(&sessions);
        let status = fuigo_test_support::env::child_command()
            .args(["--exact", "permission::state::tests::r1h3_without_session_persistence_permission_state_touches_nothing_under_sessions", "--nocapture"])
            .env("R1H3_CHILD", "1")
            .env("FUIGO_HOME", &home)
            .env("R1H3_OLD", &old)
            .env("R1H3_COLD", &cold)
            .status()
            .unwrap();
        assert!(status.success(), "the child run failed");
        let after = snap(&sessions);
        let names = |s: &Vec<(
            std::path::PathBuf,
            u64,
            Option<std::time::SystemTime>,
            Vec<u8>,
        )>| {
            s.iter()
                .map(|e| e.0.display().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&before),
            names(&after),
            "files were created or removed under sessions/"
        );
        assert!(
            before == after,
            "a file under sessions/ was modified: {}",
            String::from_utf8_lossy(&std::fs::read(&file).unwrap_or_default())
        );
    }
}
