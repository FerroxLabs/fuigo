//! What a running sandbox still protects.
//!
//! Each protected file is a mount of its own. When a process outside the sandbox replaces or deletes the file, the
//! kernel drops that mount in here, and the new file is open to whatever the rest of the sandbox allows. This module
//! remembers what was protected at startup, notices what no longer is, and keeps commands out of the top level of the
//! Fuigo home with a Landlock layer of their own, which does not depend on any mount.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[cfg(feature = "enforce")]
use fuigo_tty_utils::repo_exec::RepoExecClass;

use crate::child_net::Runs;

#[derive(Default)]
struct State {
    /// Every write-protected path, mounted or not.
    read_only: Vec<PathBuf>,
    /// Those that were mounted read-only at startup: one that no longer is has lost its mount.
    mounted: Vec<PathBuf>,
    /// The read-denied paths with the device and inode of the placeholder over each.
    hidden: Vec<(PathBuf, u64, u64)>,
    home: HomeGuard,
    #[cfg_attr(not(feature = "enforce"), allow(dead_code))]
    own: Option<OwnWrites>,
}

/// What Fuigo's own work may write once a profile is in effect. Its threads can be older than the limits.
#[cfg_attr(not(feature = "enforce"), allow(dead_code))]
struct OwnWrites {
    /// The profile's write grants.
    grants: Vec<PathBuf>,
    /// Where Fuigo was started: the repository of a git command that names no folder.
    launch: PathBuf,
    /// What every git command gets beside folders of its repository, by where each path led before any command ran.
    worktrees: [PathBuf; 2],
    /// What plugin work gets beside that.
    plugins: [PathBuf; 2],
}

/// How commands are kept from writing the top level of the Fuigo home.
#[derive(Default)]
#[cfg_attr(not(feature = "enforce"), allow(dead_code))]
enum HomeGuard {
    /// Only the mounts do it.
    #[default]
    None,
    /// The profile does not grant it, only `roots` elsewhere or inside it.
    NotGranted { home: PathBuf, roots: Vec<PathBuf> },
    /// Each command gets the profile's write grants without it.
    Layer(HomeLayer),
}

#[cfg_attr(not(feature = "enforce"), allow(dead_code))]
struct HomeLayer {
    home: PathBuf,
    /// The profile's other write grants.
    roots: Vec<PathBuf>,
    /// The unprotected files beside protected entries at startup. By name, and not whatever is there at a spawn: that
    /// could be a temporary file about to be renamed to a protected name.
    files: Vec<PathBuf>,
}

static STATE: RwLock<State> = RwLock::new(State {
    read_only: Vec::new(),
    mounted: Vec::new(),
    hidden: Vec::new(),
    home: HomeGuard::None,
    own: None,
});

fn state() -> RwLockReadGuard<'static, State> {
    STATE.read().unwrap_or_else(PoisonError::into_inner)
}

fn state_mut() -> RwLockWriteGuard<'static, State> {
    STATE.write().unwrap_or_else(PoisonError::into_inner)
}

fn is_mounted_read_only(path: &Path) -> bool {
    matches!(crate::path_is_effectively_readonly(path), Ok(true))
}

/// `path` as the grants are spelled. The last component stays: a link can be the protected entry.
fn as_granted(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => crate::git_write_deny::canonical_path(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// Remember write-protected `paths`, and warn about each file among them that has already lost its mount.
pub(crate) fn record_read_only(paths: Vec<PathBuf>) {
    let mut state = state_mut();
    for spelled in paths {
        let path = as_granted(&spelled);
        if state.read_only.contains(&path) {
            continue;
        }
        if spelled != path {
            state.read_only.push(spelled);
        }
        if is_mounted_read_only(&path) {
            state.mounted.push(path.clone());
        } else {
            crate::startup_warnings::warn_once(
                format!("lost-mount:{}", path.display()),
                format!("warning: {}", lost_text(&path)),
            );
        }
        state.read_only.push(path);
    }
}

/// Watch the mount over `path`, a folder commands may still write in part.
pub(crate) fn record_mount(path: PathBuf) {
    let mut state = state_mut();
    if !state.mounted.contains(&path) {
        state.mounted.push(path);
    }
}

#[cfg(feature = "enforce")]
pub(crate) fn record_hidden(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let entry = (path.to_path_buf(), meta.dev(), meta.ino());
        let mut state = state_mut();
        if !state.hidden.contains(&entry) {
            state.hidden.push(entry);
        }
    }
}

fn lost_text(path: &Path) -> String {
    format!(
        "{} was replaced or deleted outside this sandbox, so the sandbox no longer keeps commands from writing it. \
         Restart Fuigo to protect it again.",
        path.display()
    )
}

fn exposed_text(path: &Path) -> String {
    format!(
        "{} is on the sandbox's deny list, but it was replaced, moved or deleted outside this sandbox and is no longer \
         hidden. New commands are refused, only your hooks still run; restart Fuigo to hide it again.",
        path.display()
    )
}

impl State {
    /// The read-denied paths whose placeholder is gone. A missing path counts: moving a file away leaves its content
    /// readable under the new name.
    fn exposed(&self) -> impl Iterator<Item = &Path> {
        self.hidden
            .iter()
            .filter(|(path, dev, ino)| {
                !std::fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.dev() == *dev && meta.ino() == *ino)
            })
            .map(|(path, ..)| path.as_path())
    }

    /// Whether `path` stays closed to commands without its mount.
    fn guarded(&self, path: &Path) -> bool {
        match &self.home {
            HomeGuard::None => false,
            HomeGuard::NotGranted { home, roots } => {
                path.starts_with(home) && !roots.iter().any(|root| path.starts_with(root))
            }
            HomeGuard::Layer(layer) => {
                path.starts_with(&layer.home)
                    && !layer.roots.iter().any(|root| path.starts_with(root))
                    && (layer.is_protected(path, &self.read_only)
                        || layer.holds_protected(path, &self.read_only))
            }
        }
    }
}

/// One note for each protected path commands can reach now although they could not at startup.
pub(crate) fn notices() -> Vec<String> {
    let state = state();
    let lost = state
        .mounted
        .iter()
        .filter(|path| !is_mounted_read_only(path) && !state.guarded(&as_granted(path)))
        .map(|path| lost_text(path));
    state.exposed().map(exposed_text).chain(lost).collect()
}

pub(crate) fn exposed_paths() -> Vec<PathBuf> {
    state().exposed().map(Path::to_path_buf).collect()
}

pub(crate) fn is_watching() -> bool {
    let state = state();
    !state.read_only.is_empty() || !state.hidden.is_empty()
}

pub(crate) fn file_tool_refusal(path: &Path, write: bool) -> Option<String> {
    let state = state();
    let spellings = [
        crate::git_write_deny::fold_dots(path),
        crate::git_write_deny::canonical_path(path),
    ];
    let within = |protected: &Path| {
        spellings
            .iter()
            .any(|spelling| spelling.starts_with(protected))
    };
    if let Some((hidden, ..)) = state.hidden.iter().find(|(hidden, ..)| within(hidden)) {
        return Some(format!(
            "{} is on the sandbox's deny list",
            hidden.display()
        ));
    }
    if write && let Some(protected) = state.read_only.iter().find(|path| within(path)) {
        return Some(format!(
            "the sandbox keeps {} read-only",
            protected.display()
        ));
    }
    None
}

/// What a command being started has to do between fork and exec.
pub(crate) enum ChildGuard {
    /// Print this and exit instead of running.
    Refuse(Vec<u8>),
    /// Enter this Landlock ruleset.
    #[cfg_attr(not(feature = "enforce"), allow(dead_code))]
    Layer(std::os::fd::OwnedFd),
}

/// Built in the parent for each command: Fuigo's own saves replace files in its home, so rules go stale.
pub(crate) fn child_guard(runs: Runs<'_>) -> Option<ChildGuard> {
    let state = state();
    if runs != Runs::Hook
        && let Some(path) = state.exposed().next()
    {
        let text =
            fuigo_tty_utils::scrub_unsafe_display_keep_text(&exposed_text(path)).into_owned();
        return Some(ChildGuard::Refuse(format!("error: {text}\n").into_bytes()));
    }
    #[cfg(feature = "enforce")]
    {
        let own = match runs {
            Runs::Command | Runs::Hook => None,
            Runs::Own | Runs::RepoExec(..) => state.own.as_ref(),
        };
        let extras = match runs {
            Runs::RepoExec(class, dir) => state.extras(class, dir),
            _ => Vec::new(),
        };
        if let HomeGuard::Layer(layer) = &state.home {
            match layer.ruleset(&state.read_only, &extras) {
                Ok(fd) => return Some(ChildGuard::Layer(fd)),
                Err(error) => {
                    drop(state);
                    layer_unavailable(&error);
                    return child_guard(runs);
                }
            }
        }
        if let Some(own) = own {
            match write_ruleset(&own.grants, &extras) {
                Ok(fd) => return Some(ChildGuard::Layer(fd)),
                Err(error) => {
                    crate::startup_warnings::warn_once(
                        "own-limits".to_owned(),
                        format!(
                            "warning: Fuigo's own git runs without the sandbox's write limits ({error})"
                        ),
                    );
                }
            }
        }
    }
    None
}

impl ChildGuard {
    /// # Safety
    /// After fork / before exec. Only system calls on what the parent built: no allocation, lock or formatting.
    pub(crate) unsafe fn enter(&self) {
        match self {
            Self::Refuse(text) => unsafe {
                libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len());
                libc::_exit(126);
            },
            Self::Layer(fd) => {
                const TEXT: &[u8] =
                    b"warning: the sandbox could not close the Fuigo home to this command\n";
                // Warn, never refuse: the mounts still protect what was not replaced
                if !enter_layer(fd) {
                    unsafe { libc::write(libc::STDERR_FILENO, TEXT.as_ptr().cast(), TEXT.len()) };
                }
            }
        }
    }
}

/// Put this thread, and what it starts, under `ruleset` for good. Only system calls.
fn enter_layer(ruleset: &std::os::fd::OwnedFd) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: plain system calls on an open descriptor
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0) == 0
    }
}

/// See [`crate::write_limited`].
#[cfg(feature = "enforce")]
pub(crate) fn write_limited<T: Send>(
    target: PathBuf,
    write: impl FnOnce(PathBuf) -> std::io::Result<T> + Send,
) -> std::io::Result<T> {
    let state = state();
    let HomeGuard::Layer(layer) = &state.home else {
        drop(state);
        return write(target);
    };
    let target = as_granted(&target);
    // The layer allows no new file beside a protected entry, but the file tools do. Commands cannot swap those folders.
    let beside_protected = target.parent().is_some_and(|folder| {
        folder == layer.home
            || folder.starts_with(&layer.home) && layer.holds_protected(folder, &state.read_only)
    }) && !layer.is_protected(&target, &state.read_only);
    drop(state);
    if beside_protected {
        return write(target);
    }
    let Some(ChildGuard::Layer(ruleset)) = child_guard(Runs::Hook) else {
        return write(target);
    };
    on_limited_thread(&ruleset, || write(target))?
}

/// See [`crate::with_command_limits`].
#[cfg(feature = "enforce")]
pub(crate) fn with_command_limits<T: Send>(work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    match child_guard(Runs::Own) {
        None => Ok(work()),
        Some(ChildGuard::Refuse(text)) => Err(std::io::Error::other(
            String::from_utf8_lossy(&text).trim_end().to_owned(),
        )),
        Some(ChildGuard::Layer(ruleset)) => on_limited_thread(&ruleset, work),
    }
}

/// Run `work` on a thread of its own: the layer cannot be taken off again.
#[cfg(feature = "enforce")]
fn on_limited_thread<T: Send>(
    ruleset: &std::os::fd::OwnedFd,
    work: impl FnOnce() -> T + Send,
) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().spawn_scoped(scope, || {
            if !enter_layer(ruleset) {
                layer_unavailable(&std::io::Error::last_os_error().to_string());
            }
            work()
        })?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// Fall back to the mounts alone: a replaced settings file is then reported by [`notices`].
#[cfg(feature = "enforce")]
fn layer_unavailable(error: &str) {
    state_mut().home = HomeGuard::None;
    crate::startup_warnings::warn_once(
        "home-layer".to_owned(),
        format!(
            "warning: this system cannot close the Fuigo home to sandboxed commands ({error}); a settings file replaced \
             while a session runs is writable for commands until Fuigo restarts"
        ),
    );
}

/// Remember what Fuigo's own work may write, given the profile's write `grants`. Called before any command runs: later
/// a command could have put a link in place of a folder.
#[cfg(feature = "enforce")]
pub(crate) fn record_own_writes(workspace: &Path, grants: Vec<PathBuf>) {
    let home = crate::paths::fuigo_home();
    let folders = |names: [&str; 2]| {
        names.map(|name| crate::git_write_deny::canonical_path(&home.join(name)))
    };
    state_mut().own = Some(OwnWrites {
        grants,
        launch: workspace.to_path_buf(),
        worktrees: folders(["worktrees", "worktree_pool"]),
        plugins: folders(["installed-plugins", "marketplace-cache"]),
    });
}

/// The git folder that all checkouts of the repository around `dir` share. No link leads to it.
#[cfg(feature = "enforce")]
fn shared_git_dir(dir: &Path) -> Option<PathBuf> {
    crate::git_write_deny::git_layout(dir, fuigo_dirs::home_dir().as_deref())
        .map(|layout| layout.common_dir)
}

#[cfg(feature = "enforce")]
thread_local! {
    /// The folder of the worktree that this thread is making.
    static DESTINATION: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// See [`crate::prepare_worktree_add`].
#[cfg(feature = "enforce")]
pub(crate) struct Destination {
    made: Option<PathBuf>,
}

#[cfg(feature = "enforce")]
impl Drop for Destination {
    fn drop(&mut self) {
        DESTINATION.take();
        // Only goes while empty, so when git made no worktree
        let _ = self.made.as_ref().map(std::fs::remove_dir);
    }
}

/// See [`crate::prepare_worktree_add`].
#[cfg(feature = "enforce")]
pub(crate) fn prepare_worktree_add(repository: &Path, dest: Option<&Path>) -> Option<Destination> {
    let grants = state().own.as_ref()?.grants.clone();
    // Where one of these cannot be made, git says why
    if let Some(git) = shared_git_dir(repository) {
        let _ = std::fs::create_dir(git.join("worktrees"));
    }
    let dest = dest?;
    let real = as_granted(dest);
    let writable = |path: &Path| grants.iter().any(|grant| path.starts_with(grant));
    // A command may have put a link there that leads out of what it can write
    let planted = !writable(&real)
        && dest
            .ancestors()
            .skip(1)
            .any(|dir| writable(&crate::git_write_deny::canonical_path(dir)));
    if planted {
        return None;
    }
    let _ = real.parent().map(std::fs::create_dir_all);
    let made = std::fs::create_dir(&real).is_ok();
    // Git takes an empty folder and refuses any other
    let empty = std::fs::read_dir(&real).is_ok_and(|mut entries| entries.next().is_none());
    DESTINATION.set(empty.then(|| real.clone()));
    Some(Destination {
        made: made.then_some(real),
    })
}

#[cfg(feature = "enforce")]
impl State {
    /// The folders a command of `class` in `dir` may write beside the profile's grants. One that lies in a protected
    /// path, or holds one that has lost its mount, is left out: the command then fails and nothing more is open.
    fn extras(&self, class: RepoExecClass<'_>, dir: Option<&Path>) -> Vec<PathBuf> {
        let Some(own) = &self.own else {
            return Vec::new();
        };
        let home = crate::git_write_deny::canonical_path(&crate::paths::fuigo_home());
        let git = shared_git_dir(dir.unwrap_or(&own.launch));
        let mut others = own.worktrees.to_vec();
        match class {
            RepoExecClass::Repository => others.extend(DESTINATION.with_borrow(Clone::clone)),
            RepoExecClass::Plugins => others.extend_from_slice(&own.plugins),
            // Only here the git folder itself: its settings and hooks are open too, often without a mount
            RepoExecClass::DeleteRefs(names) => {
                others = git
                    .iter()
                    .filter(|git| !names.iter().any(|name| log_is_elsewhere(git, name)))
                    .cloned()
                    .collect();
            }
        }
        git.iter()
            .flat_map(|git| {
                ["worktrees", "objects", "refs", "logs", "lfs", "reftable"]
                    .map(|name| git.join(name))
            })
            .chain(others)
            .filter(|extra| {
                !home.starts_with(extra)
                    && !self.read_only.iter().any(|path| extra.starts_with(path))
                    && !self
                        .mounted
                        .iter()
                        .any(|path| path.starts_with(extra) && !is_mounted_read_only(path))
            })
            .collect()
    }
}

/// Whether links lead the log of the ref `name` to another place in the folder `git`. Git deletes the log by its path,
/// so that could be a hook.
#[cfg(feature = "enforce")]
fn log_is_elsewhere(git: &Path, name: &str) -> bool {
    // at-rest: outside-roots git's own ref log inside a repository, never <fuigo_home>/logs
    let log = git.join("logs").join(name);
    let real = as_granted(&log);
    real != log && real.starts_with(git)
}

/// A Landlock ruleset that lets a program write `paths` and `extras` only. Reading stays as the profile has it. An
/// extra is left out unless it is a real folder that no link leads to: commands may write the folder around it.
#[cfg(feature = "enforce")]
fn write_ruleset(paths: &[PathBuf], extras: &[PathBuf]) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::fd::{AsFd, AsRawFd};

    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr,
    };
    let write = AccessFs::from_write(ABI::V3);
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(write)
        .and_then(Ruleset::create)
        .map_err(|e| e.to_string())?;
    let all = paths.iter().map(|path| (path, false));
    for (path, extra) in all.chain(extras.iter().map(|path| (path, true))) {
        // Gone since the profile was applied: nothing to grant
        let (Ok(fd), Ok(meta)) = (PathFd::new(path), std::fs::metadata(path)) else {
            continue;
        };
        let opened = format!("/proc/self/fd/{}", fd.as_fd().as_raw_fd());
        let real = || std::fs::read_link(opened).is_ok_and(|opened| opened == *path);
        if extra && !(meta.is_dir() && real()) {
            continue;
        }
        let access = if meta.is_dir() {
            write
        } else {
            write & AccessFs::from_file(ABI::V3)
        };
        rules = rules
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| e.to_string())?;
    }
    Option::<std::os::fd::OwnedFd>::from(rules)
        .ok_or_else(|| "its kernel has no usable Landlock".to_owned())
}

/// Choose how commands are kept out of the top level of `home`, given the profile's write grants.
#[cfg(feature = "enforce")]
pub(crate) fn guard_home(home: &Path, grants: &[PathBuf]) {
    let home = crate::git_write_deny::canonical_path(home);
    let roots = grants
        .iter()
        .filter(|grant| **grant != home)
        .cloned()
        .collect();
    if !grants.iter().any(|grant| home.starts_with(grant)) {
        state_mut().home = HomeGuard::NotGranted { home, roots };
        return;
    }
    // Landlock cannot take one folder back out of a granted parent
    if grants
        .iter()
        .any(|grant| *grant != home && home.starts_with(grant))
    {
        return;
    }
    let mut layer = HomeLayer {
        home,
        roots,
        files: Vec::new(),
    };
    let mut state = state_mut();
    let mut files = Vec::new();
    // A home that cannot be listed fails the probe below
    let _ = layer.unprotected(&layer.home, &state.read_only, &mut |path, kind| {
        if kind.is_file() {
            files.push(path);
        }
    });
    layer.files = files;
    let probe = layer.ruleset(&state.read_only, &[]);
    match probe {
        Ok(_) => state.home = HomeGuard::Layer(layer),
        Err(error) => {
            drop(state);
            layer_unavailable(&error);
        }
    }
}

impl HomeLayer {
    /// Whether leaving `protected` out of the home's grants closes it: not if another write grant covers it.
    fn closes(&self, protected: &Path) -> bool {
        !self.roots.iter().any(|root| protected.starts_with(root))
    }

    /// Whether `path`, inside the home, is a protected entry or lies in one.
    fn is_protected(&self, path: &Path, read_only: &[PathBuf]) -> bool {
        let top = path
            .strip_prefix(&self.home)
            .ok()
            .and_then(|rest| rest.iter().next());
        fuigo_config::TRUST_BOUNDARY_FILENAMES
            .iter()
            .chain(fuigo_config::SPAWN_CONFIG_FILENAMES)
            .chain(&["hooks", "hooks-paths", fuigo_config::REMOTE_PAIRING_DIR])
            .any(|name| top == Some(std::ffi::OsStr::new(name)))
            || read_only
                .iter()
                .any(|protected| path.starts_with(protected) && self.closes(protected))
    }

    /// Whether a protected entry lies below `path`: Landlock cannot take it back out of a grant on `path`.
    fn holds_protected(&self, path: &Path, read_only: &[PathBuf]) -> bool {
        read_only.iter().any(|protected| {
            protected != path && protected.starts_with(path) && self.closes(protected)
        })
    }
}

#[cfg(feature = "enforce")]
impl HomeLayer {
    /// Report the unprotected entries of `dir`, entering only the folders that hold a protected one.
    fn unprotected(
        &self,
        dir: &Path,
        read_only: &[PathBuf],
        found: &mut dyn FnMut(PathBuf, std::fs::FileType),
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)?.flatten() {
            let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
                continue;
            };
            if kind.is_symlink() || self.is_protected(&path, read_only) {
                continue;
            }
            if !self.holds_protected(&path, read_only) {
                found(path, kind);
            } else if kind.is_dir() {
                // One that cannot be listed stays closed
                let _ = self.unprotected(&path, read_only, found);
            }
        }
        Ok(())
    }

    /// The profile's write grants, with the home's unprotected folders and files in place of the home itself, and
    /// `extras`.
    fn ruleset(
        &self,
        read_only: &[PathBuf],
        extras: &[PathBuf],
    ) -> Result<std::os::fd::OwnedFd, String> {
        let mut paths = self.roots.clone();
        self.unprotected(&self.home, read_only, &mut |path, kind| {
            if kind.is_dir() || self.files.contains(&path) {
                paths.push(path);
            }
        })
        .map_err(|e| e.to_string())?;
        write_ruleset(&paths, extras)
    }
}
