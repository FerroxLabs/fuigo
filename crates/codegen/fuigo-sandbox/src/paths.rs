//! Filesystem path tables for sandbox profiles.

use std::path::{Path, PathBuf};

use crate::git_write_deny::git_layout;

// ── Fuigo state directory ────────────────────────────────────────────────────

/// Fuigo state directory (`$FUIGO_HOME` or `~/.fuigo`).
pub(crate) fn fuigo_home() -> PathBuf {
    fuigo_config::fuigo_home()
}

/// The sessions root used by sandbox grants, diagnostics, and the root audit log.
/// This names the root; writes within individual session folders use SessionWriter.
pub(crate) fn sessions_root() -> PathBuf {
    fuigo_config::sessions_root()
}

/// On-disk JSONL audit log under the sessions directory.
///
/// Strict writes it via the sessions directory grant (not a file grant on the fuigo home parent, which would follow a planted symlink).
pub(crate) fn sandbox_events_log_path() -> PathBuf {
    sessions_root().join("sandbox-events.jsonl")
}

// ── Device files & directories ──────────────────────────────────────────────

/// Device files that need write access for normal tool operation.
///
/// These are individual files (use `allow_file`, not `allow_path`).
/// Directory nodes under `/dev` belong in [`DEVICE_DIRS`].
#[cfg(all(feature = "enforce", unix))]
pub(crate) const DEVICE_FILES: &[&str] = &[
    "/dev/null",    // output sink — used by virtually every CLI tool
    "/dev/zero",    // zero source — used by memory allocators
    "/dev/random",  // entropy — used by crypto/TLS
    "/dev/urandom", // entropy — used by crypto/TLS
    "/dev/tty",     // controlling terminal — used by git, ssh, gpg
    "/dev/ptmx",    // PTY allocation — used by terminal spawning
];

/// Device directories that need write access (use `allow_path`, not `allow_file`).
#[cfg(all(feature = "enforce", unix))]
pub(crate) const DEVICE_DIRS: &[&str] = &[
    "/dev/pts", // PTY slaves (Linux)
    "/dev/fd",  // fd table (symlink to /proc/self/fd on Linux; a directory)
];

// ── Temporary directories ───────────────────────────────────────────────────

/// Temporary directories that need write access.
///
/// On macOS, programs use both `/tmp` (symlink to `/private/tmp`) and `/private/var/folders/` (the real `TMPDIR` / `NSTemporaryDirectory()`).
pub(crate) fn temp_writable_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];

    // macOS: /tmp is a symlink to /private/tmp, but the real TMPDIR is under /private/var/folders
    // Also include /private/tmp since Seatbelt may resolve the symlink.
    if cfg!(target_os = "macos") {
        for p in ["/private/tmp", "/private/var/tmp", "/private/var/folders"] {
            let pb = PathBuf::from(p);
            if pb.exists() && pb.is_dir() {
                paths.push(pb);
            }
        }
    }

    // Respect $TMPDIR if it points somewhere else (e.g. custom Linux setups).
    if let Ok(tmpdir) = std::env::var("TMPDIR") {
        let pb = PathBuf::from(&tmpdir);
        if pb.exists() && pb.is_dir() && !paths.contains(&pb) {
            paths.push(pb);
        }
    }

    paths
}

/// The subscription store outside the fuigo home (`FUIGO_SUBSCRIPTIONS_PATH`), which the profiles grant as they grant the
/// fuigo home: token renewal writes it. Only an existing real folder, so a grant neither creates one nor follows a link.
pub(crate) fn subscriptions_override() -> Option<PathBuf> {
    fuigo_dirs::subscriptions_dir_override().filter(|dir| {
        dir.is_absolute() && std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir())
    })
}

// ── Essential writable paths ────────────────────────────────────────────────

/// Writable directory paths for the workspace profile (full `fuigo_home()` and temp).
/// Device files are handled separately via `allow_file` in `to_capability_set_with_config`.
pub(crate) fn essential_writable_paths(workspace: &Path) -> Vec<PathBuf> {
    let mut paths = vec![workspace.to_path_buf(), fuigo_home()];
    paths.extend(subscriptions_override());
    paths.extend(temp_writable_paths());
    paths
}

/// Writable directory paths for the strict profile (workspace, sessions, and temp).
///
/// Strict may read `fuigo_home()` but must not write the parent.
/// Events JSONL lives under `sessions/`.
///
/// With session persistence off (F12, `--no-session-persistence`) the session tree is not granted: applying a grant
/// creates a missing directory, and a run that persists nothing must not make `<fuigo_home>/sessions` (review r2).
pub(crate) fn essential_writable_paths_strict(workspace: &Path) -> Vec<PathBuf> {
    strict_writable_paths(workspace, fuigo_config::session_persistence_disabled())
}

fn strict_writable_paths(workspace: &Path, persistence_off: bool) -> Vec<PathBuf> {
    let mut paths = vec![workspace.to_path_buf()];
    if !persistence_off {
        paths.push(sessions_root());
    }
    paths.extend(temp_writable_paths());
    paths
}

/// Writable directory paths for the read-only profile (minimal: just ~/.fuigo + temp).
/// Device files are handled separately via `allow_file` in `to_capability_set_with_config`.
pub(crate) fn essential_writable_paths_minimal() -> Vec<PathBuf> {
    let mut paths = vec![fuigo_home()];
    paths.extend(subscriptions_override());
    paths.extend(temp_writable_paths());
    paths
}

// ── Repository grants ───────────────────────────────────────────────────────

/// What a [`GitLayout`] adds that the workspace grant does not already cover.
fn outside_workspace(workspace: &Path, paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let root = crate::git_write_deny::canonical_path(workspace);
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !path.starts_with(&root) && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Write grants for the repository metadata a commit from `workspace` writes: its git directory and common directory
/// ([`GitLayout`]). The git write-deny keeps their hooks and config read-only.
pub(crate) fn git_write_paths(workspace: &Path) -> Vec<PathBuf> {
    let Some(layout) = git_layout(workspace, fuigo_dirs::home_dir().as_deref()) else {
        return Vec::new();
    };
    outside_workspace(workspace, vec![layout.git_dir, layout.common_dir])
}

/// Read grants for the repository a launch sits in: its top folder (project config and hooks), git directory and common
/// directory, and for a submodule the enclosing repository's git directory (the trust key reads its index).
pub(crate) fn git_read_paths(workspace: &Path) -> Vec<PathBuf> {
    let Some(layout) = git_layout(workspace, fuigo_dirs::home_dir().as_deref()) else {
        return Vec::new();
    };
    let mut paths = vec![layout.top, layout.git_dir, layout.common_dir];
    paths.extend(layout.superproject_git_dir);
    outside_workspace(workspace, paths)
}

// ── Grants named by the environment ─────────────────────────────────────────

/// Variables naming the CA certificate files and directories TLS clients read (OpenSSL, Node, Python requests, curl,
/// git, and Fuigo's own extra bundle).
const CA_PATH_VARS: &[&str] = &[
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "FUIGO_EXTRA_CA_BUNDLE",
];

/// Read grants for the CA files and directories the environment names: each as named and as the file a link leads to,
/// and for a directory also where its linked entries lead (a hashed certificate directory is mostly links). Anything
/// beneath `covered` (the profile's other read grants, such as the system certificate store) is left out.
pub(crate) fn ca_read_paths(covered: &[PathBuf]) -> Vec<PathBuf> {
    ca_read_paths_from(|name| std::env::var_os(name), covered)
}

/// Entries of one CA directory followed to their link targets; a bound keeps a huge directory from stalling startup.
const CA_DIR_ENTRIES_LIMIT: usize = 4096;

fn ca_read_paths_from(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    covered: &[PathBuf],
) -> Vec<PathBuf> {
    let is_covered = |path: &Path| covered.iter().any(|root| path.starts_with(root));
    let mut out = Vec::new();
    // Whether `path` was new: an already covered directory is not walked again
    // Only `SSL_CERT_DIR` names a directory (a grant on all beneath it); anything else, and every linked entry, must
    // lead to a regular file
    let mut add = |path: &Path, dir_ok: bool| {
        let Ok(real) = dunce::canonicalize(path) else {
            return false;
        };
        if !(real.is_file() || dir_ok && real.is_dir()) {
            return false;
        }
        let mut added = false;
        for grant in [path.to_path_buf(), real] {
            if !is_covered(&grant) && !out.contains(&grant) {
                out.push(grant);
                added = true;
            }
        }
        added
    };
    for name in CA_PATH_VARS {
        let Some(value) = var(name).filter(|value| !value.is_empty()) else {
            continue;
        };
        // `SSL_CERT_DIR` is a list, as `PATH` is
        let paths: Vec<PathBuf> = if *name == "SSL_CERT_DIR" {
            std::env::split_paths(&value).collect()
        } else {
            vec![PathBuf::from(value)]
        };
        // A relative value is resolved by each client from its own working directory: no fixed place to grant
        for path in paths.iter().filter(|path| path.is_absolute()) {
            if !add(path, *name == "SSL_CERT_DIR") {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten().take(CA_DIR_ENTRIES_LIMIT) {
                    if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                        add(&entry.path(), false);
                    }
                }
            }
        }
    }
    out
}

/// The login store: `$FUIGO_AUTH_PATH` when set, used as given (the auth manager's rule), else `<fuigo home>/auth.json`.
fn auth_store_path() -> PathBuf {
    std::env::var("FUIGO_AUTH_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| fuigo_home().join("auth.json"))
}

/// Pin the login store when `read_write` grants the file itself: Landlock binds that grant to its inode, so other windows
/// must rewrite it in place while this session lives (`fuigo_secrets::in_place::pin`). Without the pin their renames end
/// the session's own saves, and it keeps its renewals in memory.
#[cfg(all(feature = "enforce", target_os = "linux"))]
pub(crate) fn pin_auth_store(read_write: &[PathBuf]) -> Option<std::fs::File> {
    let path = auth_store_path();
    if !read_write.contains(&path) {
        return None;
    }
    fuigo_secrets::in_place::pin(&path)
        .inspect_err(|error| tracing::warn!(%error, "the login store could not be pinned"))
        .ok()
}

/// Pin the login store when this process may write it but not create a file beside it: a Fuigo started by a sandboxed
/// session, whose commands get the files of the Fuigo home one by one. That grant is bound to the inode too.
#[cfg(all(feature = "enforce", target_os = "linux"))]
pub(crate) fn pin_inherited_auth_store() -> Option<std::fs::File> {
    let path = auth_store_path();
    let open = || std::fs::File::options().write(true).open(&path);
    open().ok()?;
    let probe = path.with_file_name(format!(".auth-store-probe.{}", std::process::id()));
    match std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            return None;
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(_) => return None,
    }
    fuigo_secrets::in_place::pin(&path)
        .inspect_err(|error| tracing::warn!(%error, "the login store could not be pinned"))
        .ok()
}

/// The login store a renewal rewrites in place ([`auth_store_path`]) and the lock file beside it the writer holds, each
/// when it is a regular file with one link: never a symlink, a missing file, or one shared with another name.
pub(crate) fn auth_store_write_paths() -> Vec<PathBuf> {
    let path = auth_store_path();
    let lock = path.with_file_name("auth.json.lock");
    [path, lock]
        .into_iter()
        .filter(|path| single_link_file(path))
        .collect()
}

fn single_link_file(path: &Path) -> bool {
    path.is_absolute()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && link_count(&meta) == 1)
}

#[cfg(unix)]
fn link_count(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    meta.nlink()
}

#[cfg(not(unix))]
fn link_count(_meta: &std::fs::Metadata) -> u64 {
    1
}

#[cfg(all(test, unix))]
mod grant_tests {
    use super::*;

    #[test]
    fn ca_grants_cover_the_named_file_its_link_target_and_a_linked_directory_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let store = root.join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::write(store.join("corp.pem"), "x").unwrap();
        let link = root.join("link.pem");
        std::os::unix::fs::symlink(store.join("corp.pem"), &link).unwrap();
        let hashed = root.join("hashed");
        std::fs::create_dir(&hashed).unwrap();
        std::os::unix::fs::symlink(store.join("corp.pem"), hashed.join("abcd1234.0")).unwrap();
        // A link in the certificate directory that leads to a directory is not followed
        std::os::unix::fs::symlink(&root, hashed.join("up")).unwrap();
        let env = |name: &str| match name {
            "SSL_CERT_FILE" => Some(link.clone().into_os_string()),
            "SSL_CERT_DIR" => Some(format!("relative/dir:{}", hashed.display()).into()),
            "CURL_CA_BUNDLE" => Some("".into()),
            // A file variable naming a directory grants nothing
            "NODE_EXTRA_CA_CERTS" => Some(store.clone().into_os_string()),
            _ => None,
        };
        let grants = ca_read_paths_from(env, &[]);
        // Already readable through another grant: nothing added, and the directory is not walked
        assert!(ca_read_paths_from(env, std::slice::from_ref(&root)).is_empty());
        assert!(grants.contains(&link), "{grants:?}");
        assert!(grants.contains(&store.join("corp.pem")), "{grants:?}");
        assert!(grants.contains(&hashed), "{grants:?}");
        // Only what the variables name: the store directory, the parent and a relative entry stay out
        assert!(!grants.contains(&store), "{grants:?}");
        assert!(!grants.contains(&root), "{grants:?}");
        assert!(grants.iter().all(|path| path.is_absolute()), "{grants:?}");
    }

    /// `main` (a repository with `sub/`), `wt` (its linked worktree), `main/mod` (a submodule) and `outside`.
    fn repos(root: &Path) {
        let git = root.join("main/.git");
        for dir in [
            "main/sub",
            "main/.git/hooks",
            "main/.git/worktrees/wt",
            "main/.git/modules/mod",
            "wt",
            "main/mod",
            "outside",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("worktrees/wt/commondir"), "../..\n").unwrap();
        std::fs::write(
            git.join("worktrees/wt/gitdir"),
            format!("{}\n", root.join("wt/.git").display()),
        )
        .unwrap();
        std::fs::write(
            root.join("wt/.git"),
            format!("gitdir: {}\n", git.join("worktrees/wt").display()),
        )
        .unwrap();
        std::fs::write(root.join("main/mod/.git"), "gitdir: ../.git/modules/mod\n").unwrap();
    }

    #[test]
    fn git_grants_reach_the_metadata_of_a_subfolder_worktree_and_submodule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        repos(&root);
        let git = root.join("main/.git");
        assert_eq!(git_write_paths(&root.join("main/sub")), vec![git.clone()]);
        assert_eq!(
            git_write_paths(&root.join("wt")),
            vec![git.join("worktrees/wt"), git.clone()]
        );
        assert_eq!(
            git_write_paths(&root.join("main/mod")),
            vec![git.join("modules/mod")]
        );
        // Launched at the top, the workspace grant already covers `.git`: nothing is added
        assert!(git_write_paths(&root.join("main")).is_empty());
        assert_eq!(
            git_read_paths(&root.join("main/sub")),
            vec![root.join("main"), git.clone()]
        );
        assert_eq!(
            git_read_paths(&root.join("main/mod")),
            vec![git.join("modules/mod"), git.clone()]
        );
        // Outside a repository: nothing
        assert!(git_write_paths(&root.join("outside")).is_empty());
    }

    #[test]
    fn git_grants_never_follow_a_planted_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        repos(&root);
        let secret = root.join("outside");
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // Straight at a folder that is no git directory of this checkout
        std::fs::write(ws.join(".git"), format!("gitdir: {}\n", secret.display())).unwrap();
        assert!(git_write_paths(&ws).is_empty());
        assert!(git_read_paths(&ws).is_empty());
        // At another checkout's worktree git directory: its backlink names that checkout, not this one
        std::fs::write(
            ws.join(".git"),
            format!(
                "gitdir: {}\n",
                root.join("main/.git/worktrees/wt").display()
            ),
        )
        .unwrap();
        assert!(git_write_paths(&ws).is_empty());
        // A forged worktree directory whose `commondir` leads elsewhere
        let fake = ws.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("commondir"), format!("{}\n", secret.display())).unwrap();
        std::fs::write(
            fake.join("gitdir"),
            format!("{}\n", ws.join(".git").display()),
        )
        .unwrap();
        std::fs::write(ws.join(".git"), "gitdir: fake\n").unwrap();
        assert!(git_write_paths(&ws).is_empty());
        // A linked `.git`
        std::fs::remove_file(ws.join(".git")).unwrap();
        std::os::unix::fs::symlink(&secret, ws.join(".git")).unwrap();
        assert!(git_write_paths(&ws).is_empty());
        assert!(crate::git_write_deny::git_layout(&ws, None).is_none());
        // A repository at the home is never granted from a folder below it
        assert!(
            crate::git_write_deny::git_layout(&root.join("main/sub"), Some(&root.join("main")))
                .is_none()
        );
        // Nor one whose top holds the home
        assert!(
            crate::git_write_deny::git_layout(&root.join("main/sub"), Some(&root.join("main/sub")))
                .is_none()
        );
    }

    #[test]
    fn auth_store_grant_only_for_a_single_link_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let auth = root.join("auth.json");
        assert!(
            !single_link_file(&auth),
            "a missing store is never granted (nor created)"
        );
        std::fs::write(&auth, "{}").unwrap();
        assert!(single_link_file(&auth));
        let link = root.join("link.json");
        std::os::unix::fs::symlink(&auth, &link).unwrap();
        assert!(
            !single_link_file(&link),
            "a symlinked store is not followed"
        );
        std::fs::hard_link(&auth, root.join("other")).unwrap();
        assert!(
            !single_link_file(&auth),
            "a store with a second name is not granted"
        );
        assert!(!single_link_file(Path::new("auth.json")));
    }
}

#[cfg(test)]
mod r2_tests {
    use super::*;

    /// Review r2 (F12): the strict profile's read_write grants name the session tree only while persistence is on.
    #[test]
    fn r2f12_strict_profile_grants_the_session_tree_only_with_persistence_on() {
        let workspace = Path::new("/work/space");
        let sessions = fuigo_config::sessions_root();
        assert!(strict_writable_paths(workspace, false).contains(&sessions));
        let off = strict_writable_paths(workspace, true);
        assert!(!off.iter().any(|p| p.starts_with(&sessions)), "{off:?}");
        assert!(
            off.contains(&workspace.to_path_buf()),
            "the workspace stays writable: {off:?}"
        );
    }

    /// Token renewal under a sandbox profile: a real `FUIGO_SUBSCRIPTIONS_PATH` folder is granted, a relative, missing or
    /// linked one is not.
    #[test]
    fn a_real_subscription_store_outside_the_home_is_granted() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let grants = |dir: &Path| {
            let _env = fuigo_test_support::EnvGuard::set("FUIGO_SUBSCRIPTIONS_PATH", dir);
            let dir = dir.to_path_buf();
            let all = [
                essential_writable_paths(Path::new("/work/space")),
                essential_writable_paths_minimal(),
            ];
            all.map(|paths| paths.contains(&dir))
        };
        assert_eq!(grants(&real), [true, true]);
        assert_eq!(grants(&temp.path().join("missing")), [false, false]);
        assert_eq!(grants(Path::new("relative")), [false, false]);
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(grants(&link), [false, false]);
        }
    }
}
