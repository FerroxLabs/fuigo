//! Launch-time unix socket deny masks for sandbox profiles.
//!
//! `/run`, `/var`, and the home directory stay readable in restricted profiles (DNS/NSS, tool config).
//! That leaves container-runtime API sockets and the D-Bus/systemd private sockets path-reachable, so profile
//! resolution denies the well-known endpoints that exist at launch.
//! These launch-time masks are defense in depth only: they cannot cover sockets created or unlinked/recreated after startup.
//! For container runtimes the session-long guarantee is the per-spawn child network filter
//! ([`crate::child_net::restrict_child_network`]). The D-Bus/systemd masks (every profile but devbox, P158, upstream
//! 48271133) block a sandboxed process from asking `systemd` or a bus service to start a unit outside the sandbox: the
//! well-known sockets plus every `unix:path=` bus the environment names. An abstract-namespace bus
//! (`unix:abstract=`) has no path to mask; it is a documented limit of the Linux backend.

use std::io;
use std::path::{Path, PathBuf};

pub(crate) const BWRAP_RUNTIME_SOCKET_DENY_ENV_VAR: &str = "__FUIGO_BWRAP_RUNTIME_SOCKET_DENY";

/// Well-known system-wide container-runtime API sockets.
const SYSTEM_SOCKETS: &[&str] = &[
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/podman/podman.sock",
    "/var/run/podman/podman.sock",
    "/run/containerd/containerd.sock",
    "/var/run/containerd/containerd.sock",
];

/// Rootless engines bind under the calling uid's runtime dir, not `/run`.
#[cfg(unix)]
const PER_UID_SOCKET_SUFFIXES: &[&str] = &[
    "docker.sock",
    "podman/podman.sock",
    "containerd/containerd.sock",
];

/// Docker Desktop binds per-user endpoints under `$HOME/.docker` (`desktop/` on Linux, `run/` on macOS).
/// They stay reachable through the home-directory read grants.
const PER_HOME_SOCKET_SUFFIXES: &[&str] =
    &[".docker/desktop/docker.sock", ".docker/run/docker.sock"];

/// System/session D-Bus and systemd private sockets.
/// Landlock and Seatbelt confine this process tree only; a message on these sockets can start a unit outside it.
pub(crate) fn dbus_socket_deny_paths() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/run/dbus/system_bus_socket"),
        PathBuf::from("/var/run/dbus/system_bus_socket"),
        PathBuf::from("/run/systemd/private"),
    ];
    #[cfg(unix)]
    {
        // SAFETY: getuid is always safe.
        let uid = unsafe { libc::getuid() };
        paths.push(PathBuf::from(format!("/run/user/{uid}/bus")));
        paths.push(PathBuf::from(format!("/run/user/{uid}/systemd/private")));
    }
    // A bus the environment names elsewhere (`unix:path=/tmp/dbus-…`) is the one clients use
    for name in DBUS_ADDRESS_ENV_VARS {
        if let Some(address) = std::env::var_os(name) {
            for path in dbus_address_socket_paths(&address.to_string_lossy()) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
    }
    paths
}

/// The environment variables a D-Bus client reads its bus address from.
const DBUS_ADDRESS_ENV_VARS: &[&str] = &["DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS"];

/// The socket paths of the `unix:path=…` entries of a D-Bus address list (`;`-separated, `,`
/// between key/value pairs, `%XX` escapes). Abstract (`unix:abstract=`) and `unix:tmpdir=`
/// addresses name no path; they are not covered here (see the module doc).
pub(crate) fn dbus_address_socket_paths(address: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in address.split(';') {
        let Some(params) = entry.trim().strip_prefix("unix:") else {
            continue;
        };
        for pair in params.split(',') {
            if let Some(value) = pair.strip_prefix("path=")
                && let Some(path) = dbus_unescape(value)
                && path.is_absolute()
            {
                out.push(path);
            }
        }
    }
    out
}

fn dbus_unescape(value: &str) -> Option<PathBuf> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(out).ok().map(PathBuf::from)
    }
}

/// Every container-runtime socket endpoint the restriction must cover.
pub(crate) fn runtime_socket_deny_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = SYSTEM_SOCKETS.iter().copied().map(PathBuf::from).collect();
    #[cfg(unix)]
    {
        // SAFETY: getuid is always safe.
        let uid = unsafe { libc::getuid() };
        for suffix in PER_UID_SOCKET_SUFFIXES {
            paths.push(PathBuf::from(format!("/run/user/{uid}/{suffix}")));
        }
    }
    if let Some(home) = fuigo_dirs::home_dir() {
        for suffix in PER_HOME_SOCKET_SUFFIXES {
            paths.push(home.join(suffix));
        }
    }
    paths
}

/// Resolve parent aliases of existing automatic socket endpoints without following endpoints.
#[cfg(test)]
pub(crate) fn materialize_runtime_socket_deny_paths() -> io::Result<Vec<PathBuf>> {
    materialize_runtime_socket_deny_paths_from(runtime_socket_deny_paths())
}

/// Materialize `policy` outside bwrap; inside bwrap, recover only the handed paths in that policy.
fn socket_deny_paths_for_resolution(policy: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    if !(cfg!(target_os = "linux") && crate::is_inside_bwrap()) {
        return materialize_runtime_socket_deny_paths_from(policy.iter().cloned());
    }
    runtime_socket_deny_paths_for_context_with_policy(
        std::env::var(BWRAP_RUNTIME_SOCKET_DENY_ENV_VAR),
        policy.to_vec(),
    )
}

fn runtime_socket_deny_paths_for_context_with_policy(
    handed: Result<String, std::env::VarError>,
    allowed: Vec<PathBuf>,
) -> io::Result<Vec<PathBuf>> {
    match handed {
        Ok(encoded) => decode_bwrap_runtime_socket_denies_with_policy(&encoded, allowed),
        Err(std::env::VarError::NotPresent) => Ok(Vec::new()),
        Err(error) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid bwrap runtime-socket deny handoff: {error}"),
        )),
    }
}

/// Missing candidates are skipped, and so are candidates behind a directory another user owns and this user may not
/// search (e.g. a root-only `/run/podman` on a non-root run): neither this process nor its sandboxed children (same uid,
/// all capabilities dropped) can reach or re-permission it, so it needs no mask. A blocking directory this user owns is
/// NOT skipped: a sandboxed child could `chmod 000` it to drop the mask for the next session and `chmod` it back. Every
/// other failure is returned.
pub(crate) fn materialize_runtime_socket_deny_paths_from(
    candidates: impl IntoIterator<Item = PathBuf>,
) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for candidate in candidates {
        let with_context = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "could not resolve runtime-socket deny path {}: {error}",
                    candidate.display()
                ),
            )
        };
        let parent = candidate.parent().ok_or_else(|| {
            with_context(io::Error::new(
                io::ErrorKind::InvalidInput,
                "endpoint has no parent directory",
            ))
        })?;
        let file_name = candidate.file_name().ok_or_else(|| {
            with_context(io::Error::new(
                io::ErrorKind::InvalidInput,
                "endpoint has no file name",
            ))
        })?;
        let canonical_parent = match dunce::canonicalize(parent) {
            Ok(parent) => parent,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && blocked_by_foreign_directory(&candidate) =>
            {
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&candidate) {
                    Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => {
                        continue;
                    }
                    Ok(_) => return Err(with_context(error)),
                    Err(metadata_error) => return Err(with_context(metadata_error)),
                }
            }
            Err(error) => return Err(with_context(error)),
        };
        let path = canonical_parent.join(file_name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && blocked_by_foreign_directory(&path) =>
            {
                continue;
            }
            Err(error) => return Err(with_context(error)),
        };
        if metadata.file_type().is_symlink() {
            // W-SEC-19 (OrbStack, Docker Desktop): mask the socket the link names, and on macOS the link too. On Linux
            // bwrap gets only the resolved target (R-82): it cannot mount over a link path, and a connect through the
            // link reaches the masked target. A dangling link reaches nothing.
            let target = match dunce::canonicalize(&path) {
                Ok(target) => target,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(with_context(error)),
            };
            #[cfg(target_os = "linux")]
            let masked = [target];
            #[cfg(not(target_os = "linux"))]
            let masked = [path, target];
            for path in masked {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            continue;
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Whether `endpoint` is unreachable because of a directory another user owns: the first ancestor (from `/` down) this
/// process may not search is a real directory (not a symlink) whose owner is not this effective uid. Anything that cannot
/// be decided this way (an ancestor that cannot be inspected, a symlink, no blocking ancestor) answers `false`, so the
/// caller keeps failing closed.
#[cfg(unix)]
fn blocked_by_foreign_directory(endpoint: &Path) -> bool {
    // SAFETY: geteuid is always safe.
    let euid = unsafe { libc::geteuid() };
    blocked_by_foreign_directory_with(endpoint, euid, searchable_by_this_process)
}

#[cfg(not(unix))]
fn blocked_by_foreign_directory(_endpoint: &Path) -> bool {
    false
}

#[cfg(unix)]
fn searchable_by_this_process(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c_path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path for the duration of the call.
    unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::X_OK,
            libc::AT_EACCESS,
        ) == 0
    }
}

/// [`blocked_by_foreign_directory`] with the effective uid and the search check injected (unit tests).
#[cfg(unix)]
pub(crate) fn blocked_by_foreign_directory_with(
    endpoint: &Path,
    euid: u32,
    searchable: impl Fn(&Path) -> bool,
) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(parent) = endpoint.parent() else {
        return false;
    };
    let mut ancestors: Vec<&Path> = parent.ancestors().collect();
    ancestors.reverse();
    for dir in ancestors {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if searchable(dir) {
            continue;
        }
        // The first directory this process may not search. Its own parent was searchable, so `lstat` works.
        return match std::fs::symlink_metadata(dir) {
            Ok(metadata) => metadata.file_type().is_dir() && metadata.uid() != euid,
            Err(_) => false,
        };
    }
    false
}

/// Encode the outer process's materialized automatic socket paths for bwrap re-exec.
pub(crate) fn encode_bwrap_runtime_socket_denies(paths: &[PathBuf]) -> io::Result<String> {
    serde_json::to_string(paths).map_err(io::Error::other)
}

/// Recover only handed paths that belong to the static automatic socket policy.
///
/// The handoff is provenance for defense-in-depth masks, not network authority.
/// The per-child seccomp policy remains authoritative, so an omitted entry cannot restore network access.
/// Rejecting non-policy paths keeps explicit user denies on the strict verifier path even when the environment is forged.
fn decode_bwrap_runtime_socket_denies_with_policy(
    encoded: &str,
    policy: Vec<PathBuf>,
) -> io::Result<Vec<PathBuf>> {
    let handed: Vec<PathBuf> = serde_json::from_str(encoded).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid bwrap runtime-socket deny handoff: {error}"),
        )
    })?;
    let mut paths = Vec::new();
    for path in handed {
        if !path.is_absolute() || !runtime_socket_policy_contains(&policy, &path)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "bwrap runtime-socket deny handoff path {} is not in the automatic policy",
                    path.display()
                ),
            ));
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn runtime_socket_policy_contains(policy: &[PathBuf], handed: &Path) -> io::Result<bool> {
    if policy.iter().any(|candidate| candidate == handed) {
        return Ok(true);
    }
    // W-SEC-19: the socket a policy entry links to; a handed path still names only what a static entry resolves to.
    if policy.iter().any(|candidate| {
        std::fs::symlink_metadata(candidate).is_ok_and(|meta| meta.file_type().is_symlink())
            && dunce::canonicalize(candidate).is_ok_and(|target| target == handed)
    }) {
        return Ok(true);
    }
    let Some(handed_file_name) = handed.file_name() else {
        return Ok(false);
    };
    for candidate in policy {
        if candidate.file_name() != Some(handed_file_name) {
            continue;
        }
        let Some(parent) = candidate.parent() else {
            continue;
        };
        if normalize_existing_parent_alias(parent)?.join(handed_file_name) == handed {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Normalize parent aliases without inspecting or following endpoint objects.
fn normalize_existing_parent_alias(parent: &Path) -> io::Result<PathBuf> {
    let mut missing_suffix = Vec::new();
    let mut existing = parent;
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let Some(file_name) = existing.file_name() else {
            return Ok(parent.to_path_buf());
        };
        missing_suffix.push(file_name.to_os_string());
        let Some(next) = existing.parent() else {
            return Ok(parent.to_path_buf());
        };
        existing = next;
    }
    let mut normalized = dunce::canonicalize(existing)?;
    for component in missing_suffix.iter().rev() {
        normalized.push(component);
    }
    Ok(normalized)
}

/// Append the automatic socket denials of `policy` (D-Bus/systemd, plus container runtimes when network-restricted).
///
/// Outside bwrap this discovers existing endpoints once.
/// Inside bwrap it uses only the validated outer handoff, so mounts cannot create new auto entries.
/// Explicit static-policy aliases collapse only when the materialized automatic set already covers the same endpoint.
/// Every other explicit deny stays strict.
///
/// # Errors
/// Returns an error when an existing automatic endpoint cannot be resolved or the inside-bwrap handoff is malformed or outside the static policy.
pub(crate) fn append_socket_denies(
    deny: &mut Vec<PathBuf>,
    auto_sockets: &mut Vec<PathBuf>,
    policy: &[PathBuf],
) -> io::Result<()> {
    if policy.is_empty() {
        return Ok(());
    }
    let materialized = socket_deny_paths_for_resolution(policy)?;
    merge_runtime_socket_denies(deny, &materialized, policy)?;
    for path in materialized {
        if !auto_sockets.contains(&path) {
            auto_sockets.push(path);
        }
    }
    Ok(())
}

fn merge_runtime_socket_denies(
    deny: &mut Vec<PathBuf>,
    auto_sockets: &[PathBuf],
    static_policy: &[PathBuf],
) -> io::Result<()> {
    let mut retained = Vec::with_capacity(deny.len() + auto_sockets.len());
    for path in &*deny {
        let is_covered_auto_socket = if !static_policy.contains(path) {
            false
        } else if auto_sockets.contains(path) {
            true
        } else if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            auto_sockets
                .iter()
                .any(|socket| socket.file_name() == Some(file_name))
                && auto_sockets.contains(&normalize_existing_parent_alias(parent)?.join(file_name))
        } else {
            false
        };
        if !is_covered_auto_socket {
            retained.push(path.clone());
        }
    }
    for path in auto_sockets {
        if !retained.contains(path) {
            retained.push(path.clone());
        }
    }
    *deny = retained;
    Ok(())
}

#[cfg(test)]
#[path = "runtime_sockets_tests.rs"]
mod tests;
