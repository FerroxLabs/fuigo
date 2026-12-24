//! Fuigo-owned direct global hook paths shared by shell discovery and sandbox write-deny.
//! These are `$FUIGO_HOME/hooks`, `hooks-paths`, and absolute registry targets.
//! Relative registry lines, project hooks, and vendor compat are out of scope.

use std::io;
use std::path::{Path, PathBuf};

use crate::loader::{
    MANAGED_CONFIG_FILENAME, REQUIREMENTS_FILENAME, SANDBOX_CONFIG_FILENAME,
    TRUSTED_FOLDERS_FILENAME, USER_CONFIG_FILENAME,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalHookSourceKind {
    /// `$FUIGO_HOME/hooks/` (discovered and protected).
    HookDirectory,
    /// `$FUIGO_HOME/hooks-paths` (protected; never loaded as hook JSON).
    RegistryFile,
    /// Absolute registry target (must exist before sandbox apply).
    ConfiguredSource,
    /// `$FUIGO_HOME` trust-boundary file (protected; never hook JSON or a discovery source).
    TrustBoundaryFile,
    /// An owner-controlled directory, bound as one leaf and excluded from hook discovery.
    TrustBoundaryDir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalHookSource {
    pub path: PathBuf,
    pub kind: GlobalHookSourceKind,
}

impl GlobalHookSource {
    pub fn is_dir(&self) -> bool {
        match self.kind {
            GlobalHookSourceKind::HookDirectory | GlobalHookSourceKind::TrustBoundaryDir => true,
            GlobalHookSourceKind::RegistryFile | GlobalHookSourceKind::TrustBoundaryFile => false,
            GlobalHookSourceKind::ConfiguredSource => {
                if self.path.exists() {
                    self.path.is_dir()
                } else {
                    true
                }
            }
        }
    }

    /// False for the registry file and trust-boundary paths.
    pub fn is_discovery_source(&self) -> bool {
        !matches!(
            self.kind,
            GlobalHookSourceKind::RegistryFile
                | GlobalHookSourceKind::TrustBoundaryFile
                | GlobalHookSourceKind::TrustBoundaryDir
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GlobalHookSourceError {
    #[error("cannot read hooks-paths {path}: {source}")]
    HooksPathsRead {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("symlinked FUIGO_HOME is not allowed under sandbox write-deny: {path}")]
    SymlinkedFuigoHome { path: PathBuf },
    #[error("hook source path contains a symlink component (retargetable): {path}")]
    SymlinkedSource { path: PathBuf },
    #[error("hook JSON file has hard-link aliases (st_nlink={nlink}): {path}")]
    HardLinkedHookFile { path: PathBuf, nlink: u64 },
    #[error("hook JSON path is not a regular file: {path}")]
    InvalidHookJsonFile { path: PathBuf },
    #[error("Fuigo hooks directory has wrong type (expected real directory): {path}")]
    InvalidHooksDir { path: PathBuf },
    #[error("Fuigo hooks-paths registry has wrong type (expected real file): {path}")]
    InvalidRegistryFile { path: PathBuf },
    #[error("cannot create Fuigo hooks directory {path}: {source}")]
    CreateHooksDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot create Fuigo hooks-paths registry {path}: {source}")]
    CreateRegistryFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Hard-fail omits all sources.
/// Soft `configured_error` keeps fixed slots and omits configured targets (sandbox must fail closed; discovery may log).
#[derive(Debug)]
pub struct ResolvedGlobalHookSources {
    pub sources: Vec<GlobalHookSource>,
    pub configured_error: Option<GlobalHookSourceError>,
}

impl ResolvedGlobalHookSources {
    pub fn is_incomplete(&self) -> bool {
        self.configured_error.is_some()
    }

    pub fn discovery_sources(&self) -> impl Iterator<Item = &GlobalHookSource> {
        self.sources.iter().filter(|s| s.is_discovery_source())
    }
}

/// macOS firmlinks are not attacker-retargetable; ignore in symlink scans.
fn is_system_firmlink(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("/tmp")
            | Some("/var")
            | Some("/etc")
            | Some("/private/tmp")
            | Some("/private/var")
            | Some("/private/etc")
    )
}

/// True if any existing path component is a retargetable symlink (firmlinks skipped).
pub fn path_has_symlink_component(path: &Path) -> bool {
    let mut cur = PathBuf::new();
    for c in path.components() {
        cur.push(c.as_os_str());
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                if is_system_firmlink(&cur) {
                    continue;
                }
                return true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    false
}

fn push_unique(out: &mut Vec<GlobalHookSource>, source: GlobalHookSource) {
    if !out.iter().any(|s| s.path == source.path) {
        out.push(source);
    }
}

/// Existing non-symlink directory ancestors (parent-first), excluding `/`.
pub fn existing_ancestor_chain(path: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cur = path.parent().map(Path::to_path_buf);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p == Path::new("/") {
            break;
        }
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() && !m.file_type().is_symlink() => {
                chain.push(p.clone());
            }
            Ok(_) => break,
            Err(_) => break,
        }
        cur = p.parent().map(Path::to_path_buf);
    }
    chain
}

/// Linux: true when `st_dev` differs from the parent's or the path is listed in mountinfo; other platforms return false.
pub(crate) fn is_filesystem_mountpoint(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if path == Path::new("/") {
            return true;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if let Some(parent) = path.parent()
            && let Ok(pm) = std::fs::metadata(parent)
            && meta.dev() != pm.dev()
        {
            return true;
        }
        let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else {
            return false;
        };
        let path_s = path.to_string_lossy();
        for line in mountinfo.lines() {
            let Some((left, _)) = line.split_once(" - ") else {
                continue;
            };
            let fields: Vec<&str> = left.split_whitespace().collect();
            if fields.len() < 5 {
                continue;
            }
            if fields[4] == path_s.as_ref() {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// Ancestors to RW self-bind so rename is EBUSY, walking from parent to root (never `/`).
/// Already-mounted nodes are skipped, but renameable ancestors above them are still pinned.
pub fn ancestors_to_pin_as_mountpoints(path: &Path) -> Vec<PathBuf> {
    ancestors_to_pin_as_mountpoints_with(path, is_filesystem_mountpoint)
}

pub(crate) fn ancestors_to_pin_as_mountpoints_with(
    path: &Path,
    is_mountpoint: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut cur = path.parent().map(Path::to_path_buf);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p == Path::new("/") {
            break;
        }
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_dir() && !m.file_type().is_symlink() => {
                if is_mountpoint(&p) {
                    cur = p.parent().map(Path::to_path_buf);
                    continue;
                }
                chain.push(p.clone());
            }
            Ok(_) => break,
            Err(_) => break,
        }
        cur = p.parent().map(Path::to_path_buf);
    }
    chain
}

/// Unique ancestors, rootward-first (shallowest first).
pub fn unique_ancestors_rootward(sources: &[GlobalHookSource]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut all = Vec::new();
    for s in sources {
        for anc in ancestors_to_pin_as_mountpoints(&s.path) {
            if seen.insert(anc.clone()) {
                all.push(anc);
            }
        }
    }
    all.sort_by_key(|p| p.components().count());
    all
}

fn require_real_dir(path: &Path) -> Result<(), GlobalHookSourceError> {
    let meta = std::fs::symlink_metadata(path).map_err(|source| {
        GlobalHookSourceError::CreateHooksDir {
            path: path.to_path_buf(),
            source,
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(GlobalHookSourceError::InvalidHooksDir {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn require_real_file(path: &Path) -> Result<(), GlobalHookSourceError> {
    let meta = std::fs::symlink_metadata(path).map_err(|source| {
        GlobalHookSourceError::CreateRegistryFile {
            path: path.to_path_buf(),
            source,
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(GlobalHookSourceError::InvalidRegistryFile {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn ensure_real_file_slot(path: &Path) -> Result<(), GlobalHookSourceError> {
    match open_registry_create_new(path) {
        Ok(f) => drop(f),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            require_real_file(path)?;
        }
        Err(source) => {
            return Err(GlobalHookSourceError::CreateRegistryFile {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    require_real_file(path)?;
    if path_has_symlink_component(path) {
        return Err(GlobalHookSourceError::SymlinkedSource {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

/// Ensure real `$FUIGO_HOME/hooks` dir and `hooks-paths` file (create if missing).
/// The create is race-resistant (`create_dir` / `create_new` with `O_NOFOLLOW`) and never truncates an existing registry.
/// Symlinks and wrong types are rejected.
pub fn ensure_fuigo_hook_slots(fuigo_home: &Path) -> Result<(), GlobalHookSourceError> {
    if path_has_symlink_component(fuigo_home) {
        return Err(GlobalHookSourceError::SymlinkedFuigoHome {
            path: fuigo_home.to_path_buf(),
        });
    }

    match std::fs::create_dir(fuigo_home) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(fuigo_home).map_err(|source| {
                GlobalHookSourceError::CreateHooksDir {
                    path: fuigo_home.to_path_buf(),
                    source,
                }
            })?;
        }
        Err(source) => {
            return Err(GlobalHookSourceError::CreateHooksDir {
                path: fuigo_home.to_path_buf(),
                source,
            });
        }
    }
    if path_has_symlink_component(fuigo_home) {
        return Err(GlobalHookSourceError::SymlinkedFuigoHome {
            path: fuigo_home.to_path_buf(),
        });
    }
    let fuigo_meta = std::fs::symlink_metadata(fuigo_home).map_err(|source| {
        GlobalHookSourceError::CreateHooksDir {
            path: fuigo_home.to_path_buf(),
            source,
        }
    })?;
    if fuigo_meta.file_type().is_symlink() || !fuigo_meta.file_type().is_dir() {
        return Err(GlobalHookSourceError::SymlinkedFuigoHome {
            path: fuigo_home.to_path_buf(),
        });
    }

    let hooks = fuigo_home.join("hooks");
    match std::fs::create_dir(&hooks) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            require_real_dir(&hooks)?;
        }
        Err(source) => {
            return Err(GlobalHookSourceError::CreateHooksDir {
                path: hooks,
                source,
            });
        }
    }
    require_real_dir(&hooks)?;
    if path_has_symlink_component(&hooks) {
        return Err(GlobalHookSourceError::SymlinkedSource { path: hooks });
    }

    ensure_real_file_slot(&fuigo_home.join("hooks-paths"))?;

    ensure_fuigo_trust_boundary_slots(fuigo_home)?;
    Ok(())
}

/// `$FUIGO_HOME` files that are always-trusted or trust-granting if writable.
pub const TRUST_BOUNDARY_FILENAMES: &[&str] = &[
    USER_CONFIG_FILENAME,
    TRUSTED_FOLDERS_FILENAME,
    MANAGED_CONFIG_FILENAME,
    REQUIREMENTS_FILENAME,
    SANDBOX_CONFIG_FILENAME,
    MCP_APPROVALS_FILENAME,
];

/// The held MCP definition approvals under `$FUIGO_HOME` (W-SEC-21): a sandboxed command must not approve a definition
/// it planted, so the store is a trust-boundary file.
pub const MCP_APPROVALS_FILENAME: &str = "mcp_approved_definitions.json";

/// `$FUIGO_HOME` server configs that name programs Fuigo starts at the next load. Write-denied like the trust-boundary
/// files; a missing one is created holding [`EMPTY_SERVER_CONFIG`], since an empty `lsp.json` does not parse.
pub const SPAWN_CONFIG_FILENAMES: &[&str] = &["lsp.json", "mcp.json"];
const EMPTY_SERVER_CONFIG: &str = "{}\n";

/// Whether a spawn config is write-denied: a real regular file with one link. One that is still missing (it could not be
/// created) is denied by name where the OS can deny a name that does not exist (macOS); Linux binds only what exists. A
/// linked file is skipped, never a reason to stop.
fn spawn_config_is_bindable(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        #[cfg(unix)]
        Ok(meta) => {
            use std::os::unix::fs::MetadataExt as _;
            meta.file_type().is_file() && meta.nlink() == 1
        }
        #[cfg(not(unix))]
        Ok(meta) => meta.file_type().is_file(),
        Err(e) => e.kind() == io::ErrorKind::NotFound && !cfg!(target_os = "linux"),
    }
}

/// Whether `path` is a server config in `fuigo_home` that still holds only what Fuigo put there: it names no server, so
/// it reads as a missing file.
pub fn is_seeded_server_config(path: &Path, fuigo_home: &Path) -> bool {
    path.parent().is_some_and(|dir| {
        matches!((dunce::canonicalize(dir), dunce::canonicalize(fuigo_home)), (Ok(a), Ok(b)) if a == b)
    }) && std::fs::read_to_string(path).is_ok_and(|text| text == EMPTY_SERVER_CONFIG)
}

/// Creates a missing server config, owner-only. Anything already at the name, a link included, is left as it is. A
/// failure leaves the file missing and is never a reason to stop.
fn seed_server_config(path: &Path) {
    use std::io::Write as _;
    let written = match open_registry_create_new(path) {
        Ok(mut file) => file.write_all(EMPTY_SERVER_CONFIG.as_bytes()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(error) = written {
        tracing::warn!(path = %path.display(), %error, "could not create the empty server config");
    }
}

pub const REMOTE_PAIRING_DIR: &str = "remote";
pub const REMOTE_AUTH_DIR: &str = "auth-remote";

/// Ensure real regular files for [`TRUST_BOUNDARY_FILENAMES`] and seed [`SPAWN_CONFIG_FILENAMES`] (create if missing).
/// Files are created if absent and never truncated, the same contract as `hooks-paths`.
pub(crate) fn ensure_fuigo_trust_boundary_slots(
    fuigo_home: &Path,
) -> Result<(), GlobalHookSourceError> {
    if path_has_symlink_component(fuigo_home) {
        return Err(GlobalHookSourceError::SymlinkedFuigoHome {
            path: fuigo_home.to_path_buf(),
        });
    }
    for name in TRUST_BOUNDARY_FILENAMES {
        ensure_real_file_slot(&fuigo_home.join(name))?;
    }
    for name in SPAWN_CONFIG_FILENAMES {
        seed_server_config(&fuigo_home.join(name));
    }
    Ok(())
}

/// Resolve `$FUIGO_HOME` trust-boundary paths (symlink-rejected for sandbox).
pub fn resolve_trust_boundary_sources(
    fuigo_home: &Path,
) -> Result<Vec<GlobalHookSource>, GlobalHookSourceError> {
    if path_has_symlink_component(fuigo_home) {
        return Err(GlobalHookSourceError::SymlinkedFuigoHome {
            path: fuigo_home.to_path_buf(),
        });
    }
    let mut out = Vec::with_capacity(TRUST_BOUNDARY_FILENAMES.len());
    for name in TRUST_BOUNDARY_FILENAMES {
        let path = fuigo_home.join(name);
        if path_has_symlink_component(&path) {
            return Err(GlobalHookSourceError::SymlinkedSource { path });
        }
        out.push(GlobalHookSource {
            path,
            kind: GlobalHookSourceKind::TrustBoundaryFile,
        });
    }
    for name in SPAWN_CONFIG_FILENAMES {
        let path = fuigo_home.join(name);
        if spawn_config_is_bindable(&path) {
            out.push(GlobalHookSource {
                path,
                kind: GlobalHookSourceKind::TrustBoundaryFile,
            });
        }
    }
    // Only a real directory is bound; with Remote off a missing, linked or foreign slot is not a reason to stop.
    let path = fuigo_home.join(REMOTE_PAIRING_DIR);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
        out.push(GlobalHookSource {
            path,
            kind: GlobalHookSourceKind::TrustBoundaryDir,
        });
    }
    Ok(out)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NOFOLLOW: i32 = 0x20000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
const O_NOFOLLOW: i32 = 0x0100;

fn open_registry_create_new(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

/// Resolve Fuigo-owned direct global hook sources (`reject_symlinks` for sandbox).
pub fn resolve_global_hook_sources(
    fuigo_home: Option<&Path>,
    reject_symlinks: bool,
) -> Result<ResolvedGlobalHookSources, GlobalHookSourceError> {
    let mut out = Vec::new();
    let mut configured_error = None;

    if let Some(fuigo) = fuigo_home {
        if reject_symlinks && path_has_symlink_component(fuigo) {
            return Err(GlobalHookSourceError::SymlinkedFuigoHome {
                path: fuigo.to_path_buf(),
            });
        }

        let hooks = fuigo.join("hooks");
        let hooks_paths = fuigo.join("hooks-paths");
        if reject_symlinks {
            for p in [&hooks, &hooks_paths] {
                if path_has_symlink_component(p) {
                    return Err(GlobalHookSourceError::SymlinkedSource { path: p.clone() });
                }
            }
        }

        push_unique(
            &mut out,
            GlobalHookSource {
                path: hooks,
                kind: GlobalHookSourceKind::HookDirectory,
            },
        );
        push_unique(
            &mut out,
            GlobalHookSource {
                path: hooks_paths.clone(),
                kind: GlobalHookSourceKind::RegistryFile,
            },
        );

        match std::fs::read_to_string(&hooks_paths) {
            Ok(content) => {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let path = PathBuf::from(trimmed);
                    if !path.is_absolute() {
                        continue;
                    }
                    if reject_symlinks && path_has_symlink_component(&path) {
                        return Err(GlobalHookSourceError::SymlinkedSource { path });
                    }
                    push_unique(
                        &mut out,
                        GlobalHookSource {
                            path,
                            kind: GlobalHookSourceKind::ConfiguredSource,
                        },
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                configured_error = Some(GlobalHookSourceError::HooksPathsRead {
                    path: hooks_paths,
                    source: e,
                });
            }
        }
    }

    Ok(ResolvedGlobalHookSources {
        sources: out,
        configured_error,
    })
}

pub fn missing_configured_sources(sources: &[GlobalHookSource]) -> Vec<PathBuf> {
    sources
        .iter()
        .filter(|s| s.kind == GlobalHookSourceKind::ConfiguredSource && !s.path.exists())
        .map(|s| s.path.clone())
        .collect()
}

/// The one folder under `$FUIGO_HOME/hooks` that holds the per-run env files of command hooks. Its name is not a hook
/// file name (no `.json`), so discovery never loads it, and the peer integrity check leaves out exactly this name
/// (and only while it is a real directory).
pub const HOOK_RUN_DIR: &str = "fuigo-hook-runs";

/// Create `<hooks>/HOOK_RUN_DIR` if absent and return it: a real directory (never a link), owned by the user, mode 0700.
/// A file, link or foreign-owned directory in its place is an error (the caller warns and runs the hook without an env
/// file); a wrong mode on our own directory is set back to 0700.
pub fn ensure_hook_run_dir(hooks: &Path) -> io::Result<PathBuf> {
    let run = hooks.join(HOOK_RUN_DIR);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(&run) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(&run)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "{} is not a real directory",
            run.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other(format!(
                "{} is not owned by the current user",
                run.display()
            )));
        }
        if meta.mode() & 0o777 != 0o700 {
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(run)
}

/// Discovery filename filter: `*.json`, not hidden, not editor temps.
pub fn is_direct_hook_json_name(name: &str) -> bool {
    if !name.ends_with(".json") || name.len() <= 5 {
        return false;
    }
    if name.starts_with('.') {
        return false;
    }
    if name.ends_with('~') || name.ends_with(".swp") || name.ends_with(".swo") {
        return false;
    }
    true
}

/// Immediate discovery JSON files under `dir` (sorted, non-recursive).
pub fn list_direct_hook_json_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_direct_hook_json_name(name) {
            continue;
        }
        out.push(path);
    }
    out.sort();
    Ok(out)
}

/// Regular non-symlink file with `st_nlink == 1`.
#[cfg(unix)]
pub fn validate_direct_hook_json_file(path: &Path) -> Result<(), GlobalHookSourceError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|source| {
        GlobalHookSourceError::HooksPathsRead {
            path: path.to_path_buf(),
            source,
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(GlobalHookSourceError::SymlinkedSource {
            path: path.to_path_buf(),
        });
    }
    if !meta.file_type().is_file() {
        return Err(GlobalHookSourceError::InvalidHookJsonFile {
            path: path.to_path_buf(),
        });
    }
    if meta.nlink() != 1 {
        return Err(GlobalHookSourceError::HardLinkedHookFile {
            path: path.to_path_buf(),
            nlink: meta.nlink(),
        });
    }
    Ok(())
}

#[cfg(unix)]
pub fn validated_hook_json_files_for_sources(
    sources: &[GlobalHookSource],
) -> Result<Vec<PathBuf>, GlobalHookSourceError> {
    let mut files = Vec::new();
    for s in sources {
        if !s.is_discovery_source() || !s.is_dir() || !s.path.is_dir() {
            continue;
        }
        let listed = list_direct_hook_json_files(&s.path).map_err(|source| {
            GlobalHookSourceError::HooksPathsRead {
                path: s.path.clone(),
                source,
            }
        })?;
        for f in listed {
            validate_direct_hook_json_file(&f)?;
            files.push(f);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

#[cfg(test)]
#[path = "global_hook_sources_tests.rs"]
mod tests;
