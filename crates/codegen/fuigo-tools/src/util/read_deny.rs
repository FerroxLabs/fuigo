//! The Read-deny globs ([`DenyReadGlobs`](crate::types::resources::DenyReadGlobs)) as a path filter (P198), for the
//! tools that list or check names themselves (`list_dir`, the explicit-file check of the grep tools).
//!
//! It decides with THE POLICY'S OWN matcher: the same path spellings (absolute, cwd-relative, `./`-relative, the
//! physical-cwd forms) and the same `glob::Pattern` options the permission check uses for a `Read` of the path
//! (`util::path_match`, which `fuigo-workspace`'s policy calls too). A path is filtered exactly when a `Read` of it
//! would be denied by those rules. Round 3: the search tools hand ripgrep NO excludes; they judge what it printed with [`ResultFilter`] / [`RgNullStream`].
use std::path::{Path, PathBuf};

use crate::util::path_match::{
    AliasResolution, RuleBase, literal_dir_prefix, path_match_forms, path_pattern_matches,
    physical_alias_resolution_bounded, resolve_following_symlinks, system_alias_resolution_bounded,
    system_names,
};

/// Total time `ReadDenyFilter::new` may spend resolving physical aliases across all rules. It exists only so a rule
/// prefix on a hung mount cannot stall a search forever: resolving a prefix takes microseconds, so a budget this long is
/// never reached by a busy machine, and running out of it is NOT treated as "no alias" (see `alias_unresolved`).
/// Under test the budget is out of reach of a whole-suite stall (a process spawn alone took seconds on a saturated host).
#[cfg(not(test))]
const ALIAS_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const ALIAS_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// A path filter built from Read-deny globs. Built only when there is something to deny, so a session with no read
/// rules does no matching at all (no filter object, no per-file work).
#[derive(Debug, Clone)]
pub struct ReadDenyFilter {
    cwd: PathBuf,
    /// The cwd with symlinks resolved, when it differs from the written one (resolved once, here).
    physical: Option<PathBuf>,
    /// The cwd's system names (resolved once, here).
    named: Vec<PathBuf>,
    /// `None` is the policy's tool-wide `*`.
    patterns: Vec<Option<glob::Pattern>>,
    /// The literal directory parts of the rules that are syntactically total ([`total_prefix`]).
    totals: Vec<Total>,
    /// The walked root as given and with symlinks resolved, when they differ: a root that is a symlink into a denied tree
    /// is judged by where its children really are.
    root: Option<(PathBuf, PathBuf)>,
    /// Some rule's physical alias could not be resolved within the budget (a hung mount, or a resolver still parked
    /// behind one). Whether that rule also covers a physical spelling is then unknown, and "unknown" must not read as
    /// "no": a rule spelled through a symlink would stop hiding the real path, and a denied file would be shown. So the
    /// filter fails closed and denies every path until a later build resolves cleanly.
    alias_unresolved: bool,
    /// macOS: the other names of each folder judged so far, and whether it exists; asked for once per folder.
    folders: std::sync::Arc<std::sync::Mutex<FolderNames>>,
}

type FolderNames = std::collections::HashMap<PathBuf, (Vec<PathBuf>, bool)>;

impl ReadDenyFilter {
    /// `None` when `globs` is empty (nothing to filter) or none of them compiles.
    pub fn new(cwd: &Path, globs: &[String]) -> Option<Self> {
        Self::new_with(cwd, globs, ALIAS_BUDGET, physical_alias_resolution_bounded)
    }

    /// [`Self::new`] with the alias budget and resolver injected (tests).
    pub(crate) fn new_with(
        cwd: &Path,
        globs: &[String],
        budget: std::time::Duration,
        resolve: impl Fn(&str, &str, std::time::Duration) -> AliasResolution,
    ) -> Option<Self> {
        // P175f: a rule spelled through a symlinked directory also applies to the physical spelling, which is what
        // `ResultFilter` judges a result by. The extra rules are added next to the written ones, never instead.
        // The resolution is bounded by ONE budget for the whole build (a rule prefix on a hung mount must not stall
        // a search): once it is spent, the remaining rules get no alias, as before P175f.
        let deadline = std::time::Instant::now() + budget;
        let mut alias_unresolved = false;
        let aliases: Vec<String> = globs
            .iter()
            .flat_map(|g| {
                let mut found = Vec::new();
                let Some((prefix, rest)) = literal_dir_prefix(g) else {
                    return found;
                };
                let left = || deadline.saturating_duration_since(std::time::Instant::now());
                if left().is_zero() {
                    alias_unresolved = true;
                    return found;
                }
                match resolve(&prefix, &rest, left()) {
                    AliasResolution::Alias(alias) => found.push(alias),
                    AliasResolution::NoAlias => {}
                    AliasResolution::Unresolved => alias_unresolved = true,
                }
                match system_alias_resolution_bounded(&prefix, &rest, left()) {
                    AliasResolution::Alias(aliases) => found.extend(aliases),
                    AliasResolution::NoAlias => {}
                    AliasResolution::Unresolved => alias_unresolved = true,
                }
                found
            })
            .collect();
        let globs: Vec<String> = globs.iter().cloned().chain(aliases).collect();
        let globs = globs.as_slice();
        let patterns: Vec<Option<glob::Pattern>> = globs
            .iter()
            .filter_map(|g| {
                if g == "*" {
                    Some(None)
                } else {
                    glob::Pattern::new(g).ok().map(Some)
                }
            })
            .collect();
        if patterns.is_empty() {
            return None;
        }
        let base = RuleBase::new(cwd);
        let (physical, named) = (base.resolved_physical(), base.named().to_vec());
        let totals = globs.iter().filter_map(|g| total_prefix(g)).collect();
        Some(Self {
            cwd: cwd.to_path_buf(),
            physical,
            named,
            patterns,
            totals,
            root: None,
            alias_unresolved,
            folders: Default::default(),
        })
    }

    fn denies_text(&self, path: &Path) -> bool {
        let text = path.to_string_lossy();
        let base = RuleBase::with_physical(&self.cwd, self.physical.clone(), self.named.clone());
        self.patterns.iter().any(|p| match p {
            None => true,
            Some(pat) => path_pattern_matches(&text, pat, Some(&base)),
        })
    }

    /// The same filter for a walk of `root`: a path under `root` is also judged by its place under the canonical `root`.
    pub fn rooted(mut self, root: &Path) -> Self {
        if let Ok(canonical) = dunce::canonicalize(root)
            && canonical != root
        {
            self.root = Some((root.to_path_buf(), canonical));
        }
        self
    }

    /// Whether a `Read` of `path` (absolute, or relative to the cwd) would be denied. A file is judged by the matcher.
    /// A directory is pruned (its name hidden, never entered) ONLY when a rule is syntactically total under it (see
    /// [`total_prefix`]) or the rule is the catch-all `*`; every other directory is entered and each child is judged by
    /// the matcher on its own path. Deciding "total" parses the rule text and never samples child names, so a rule
    /// like `**/*[0-9]` or `**/[!.]*` cannot hide a directory of allowed files.
    pub fn denies(&self, path: &Path, is_dir: bool) -> bool {
        let spelled = self.denies_spelling(path, is_dir);
        if spelled || !cfg!(target_os = "macos") {
            return spelled;
        }
        // Also by its folder's resolved and system names. The entry itself is not followed, as for a listed symlink.
        let abs = self.cwd.join(path);
        let (Some(folder), Some(name)) = (abs.parent(), abs.file_name()) else {
            return false;
        };
        let cache = || self.folders.lock().unwrap_or_else(|e| e.into_inner());
        let known = cache().get(folder).cloned();
        let (folders, exists) = known.unwrap_or_else(|| {
            let mut names = system_names(folder);
            names.extend(resolve_following_symlinks(folder).filter(|name| name != folder));
            let found = (names, folder.exists());
            cache().insert(folder.to_path_buf(), found.clone());
            found
        });
        if exists {
            let mut entries = folders.iter().map(|folder| folder.join(name));
            return entries.any(|entry| self.denies_spelling(&entry, is_dir));
        }
        // A file named by its inode has no folder to ask about, only a name of its own.
        fuigo_paths::system_name(&abs).is_some_and(|own| self.denies_spelling(&own, is_dir))
    }

    /// [`Self::denies`] for `path` as spelled (and under the canonical root) only.
    fn denies_spelling(&self, path: &Path, is_dir: bool) -> bool {
        if self.alias_unresolved {
            return true;
        }
        let judge = |p: &Path| {
            if is_dir {
                self.total_under(p)
            } else {
                self.denies_text(p)
            }
        };
        if judge(path) {
            return true;
        }
        match &self.root {
            Some((given, canonical)) => path
                .strip_prefix(given)
                .is_ok_and(|rel| judge(&canonical.join(rel))),
            None => false,
        }
    }

    /// Whether some rule denies EVERYTHING below directory `dir`: the catch-all, or a rule whose text is exactly
    /// `<P>/**` or `<P>/**/*` with a literal `P` that is `dir` or an ancestor of it in one of the spellings the policy
    /// matches (absolute, cwd-relative, `./`-relative, physical cwd).
    fn total_under(&self, dir: &Path) -> bool {
        if self.patterns.iter().any(Option::is_none) {
            return true;
        }
        if self.totals.is_empty() {
            return false;
        }
        let base = RuleBase::with_physical(&self.cwd, self.physical.clone(), self.named.clone());
        let forms = path_match_forms(&dir.to_string_lossy(), Some(&base));
        self.totals.iter().any(|total| match total {
            Total::Under(prefix) => forms.iter().any(|f| {
                f == prefix
                    || f.strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }),
            // `**/P/**`: only the cwd-relative spellings are considered (an absolute one is simply not claimed).
            Total::AnyDepth(name) => forms.iter().filter(|f| !f.starts_with('/')).any(|f| {
                f == name
                    || f.ends_with(&format!("/{name}"))
                    || f.contains(&format!("/{name}/"))
                    || f.starts_with(&format!("{name}/"))
            }),
        })
    }
}

/// A rule that denies everything below a directory, by its text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Total {
    /// `P/**` or `P/**/*`: everything strictly below the literal path `P`.
    Under(String),
    /// `**/P/**` or `**/P/**/*`: everything below a directory whose cwd-relative spelling ends in, or passes through, `P`.
    AnyDepth(String),
}

/// The literal directory part `P` of a rule that is syntactically total under `P`: the rule text is exactly `P/**` or
/// `P/**/*` (or `**/P/**`, `**/P/**/*`), and `P` holds no glob metacharacter (`* ? [ ] { }` or a backslash), so the matcher treats `P` literally
/// and the pattern matches every path strictly below `P` in the spelling `P` is written in (`*` and `**` match any
/// name, with or without a leading dot). A trailing-slash rule (`P/**/`) only matches paths that end in a slash, so it
/// is NOT total. Any other rule returns `None`: its directory is entered and each child judged, which can only cost
/// time, never hide an allowed file (a pruned directory's every child would be denied by the matcher anyway) and
/// never reveal more than a name the policy does not deny.
fn total_prefix(rule: &str) -> Option<Total> {
    let prefix = rule
        .strip_suffix("/**/*")
        .or_else(|| rule.strip_suffix("/**"))?;
    let meta = |p: &str| {
        p.chars()
            .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\'))
    };
    if let Some(name) = prefix.strip_prefix("**/") {
        return (!meta(name) && !name.is_empty() && !name.starts_with('/') && !name.ends_with('/'))
            .then(|| Total::AnyDepth(name.to_string()));
    }
    (!meta(prefix) && !prefix.ends_with('/')).then(|| Total::Under(prefix.to_string()))
}

/// Judges the files a search printed (P198 round 3). Every result path is judged by [`ReadDenyFilter`] as written
/// (resolved against the cwd) AND by where it really is (its directory canonicalised, cached per directory), so the
/// outcome never depends on how ripgrep spelled the path, on a symlinked cwd, root or directory, or on ripgrep's own
/// glob dialect. With no rules it denies nothing and does no work.
#[derive(Debug)]
pub struct ResultFilter {
    filter: Option<ReadDenyFilter>,
    cwd: PathBuf,
    dirs: std::collections::HashMap<PathBuf, Option<PathBuf>>,
    /// W-SEC-20: the search root is, or is an ancestor of, a [`PROCESS_ROOTS`] entry, so the walk can reach a
    /// process's private files and every result is also judged by [`is_process_private`].
    process_root: bool,
    /// The Remote stores the walk can reach (resolved once per search); every result is judged against them.
    remote_roots: RemoteRoots,
}

/// Roots whose walk reaches process-private files (W-SEC-20). A search rooted elsewhere gets no extra filtering.
const PROCESS_ROOTS: &[&str] = &["/proc"];

/// `path` with `.` dropped and `..` folded lexically (no I/O; `..` at the root stays at the root).
fn fold_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// R-396 test seam: [`RemoteRoots`] compare letter case as macOS and Windows volumes do, on any host, so a Linux run
/// checks their answer. Process-wide (the permission checks run on worker threads); it can only widen a refusal.
static STORE_CASE_FOLD_FORCED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[doc(hidden)]
pub fn fold_store_case_for_tests() {
    STORE_CASE_FOLD_FORCED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The Remote stores (`$FUIGO_HOME/remote`, `$FUIGO_HOME/auth-remote`) in each spelling a tool target can reach them
/// by: the written home with `..` folded, the canonical home (a store that does not exist yet) and the canonical store.
/// Resolved once per permission decision or search and passed in (N8), never per path spelling.
#[derive(Debug, Clone, Default)]
pub struct RemoteRoots {
    roots: Vec<PathBuf>,
    /// R-396: compare letter case as macOS and Windows volumes do, where a case variant of a store that does not exist
    /// yet IS the store once created ([`path_under`]).
    fold_case: bool,
}

impl RemoteRoots {
    pub fn resolve() -> Self {
        let Some(home) = fuigo_dirs::resolve_fuigo_home().filter(|path| path.is_absolute()) else {
            return Self::default();
        };
        let physical = dunce::canonicalize(&home).ok();
        let mut roots = Vec::new();
        for name in [
            fuigo_config::REMOTE_PAIRING_DIR,
            fuigo_config::REMOTE_AUTH_DIR,
        ] {
            let written = home.join(name);
            roots.push(fold_lexically(&written));
            if let Some(physical) = &physical {
                roots.push(physical.join(name));
            }
            roots.extend(dunce::canonicalize(written).ok());
        }
        let fold_case = cfg!(any(target_os = "macos", windows))
            || STORE_CASE_FOLD_FORCED.load(std::sync::atomic::Ordering::Relaxed);
        Self { roots, fold_case }
    }

    /// Whether `path`, `.` and `..` folded lexically, is a store or lies inside one.
    pub fn covers(&self, path: &Path) -> bool {
        let path = fold_lexically(path);
        self.roots
            .iter()
            .any(|root| path_under(root, &path, self.fold_case))
    }

    /// The roots a walk of `search` (lexical or canonical) can reach: a store inside it or containing it.
    fn reached_from(self, search: &[&Path]) -> Self {
        let fold_case = self.fold_case;
        let roots = self
            .roots
            .into_iter()
            .filter(|store| {
                search
                    .iter()
                    .any(|p| path_under(p, store, fold_case) || path_under(store, p, fold_case))
            })
            .collect();
        Self { roots, fold_case }
    }

    fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }
}

/// Whether `path` is `root` or lies beneath it, component by component (lexical: callers fold `..` and resolve links).
/// With `fold_case` each component compares ASCII-case-insensitively, so a store is matched in any letter case before
/// it exists; on a case-sensitive volume that only over-blocks, as the deny paths of the permission policy do.
fn path_under(root: &Path, path: &Path, fold_case: bool) -> bool {
    let mut path = path.components();
    root.components().all(|part| {
        path.next().is_some_and(|other| {
            if fold_case {
                part.as_os_str().eq_ignore_ascii_case(other.as_os_str())
            } else {
                part == other
            }
        })
    })
}

/// Entries of `/proc/<pid|self|thread-self>/` that are private (R-27(2)): the secret-bearing `environ`, `mem` and
/// `cmdline`, and the `root`, `cwd`, `fd`, `exe` and `map_files` links that reach any file as that process. Everything
/// else there (`status`, `mounts`, `net/*`, `limits`) stays readable.
const PROCESS_SECRETS: &[&str] = &[
    "environ",
    "mem",
    "cmdline",
    "root",
    "cwd",
    "fd",
    "exe",
    "map_files",
];

/// W-SEC-20: whether `path` names a process's private state: those [`PROCESS_SECRETS`] entries (and everything below
/// them) of `/proc/self`, `/proc/thread-self` and `/proc/<digits>`, also under `task/<tid>/`, plus `/dev/fd/**` and
/// `/dev/stdin|stdout|stderr` (aliases of `/proc/self/fd`). Lexical, on an absolute path with `.`/`..` folded; no
/// I/O. A relative path is never private (callers judge absolute forms); the rest of `/proc` (`/proc/cpuinfo`,
/// `/proc/mounts`, `/proc/net/*`, `/proc/self/status`) and ordinary files named `environ` are not.
pub fn is_process_private(path: &Path) -> bool {
    // A Windows drive or UNC path is never `/proc` or `/dev`: `C:\dev\fd` is an ordinary folder.
    if !path.is_absolute()
        || matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        )
    {
        return false;
    }
    let folded = fold_lexically(path);
    let parts: Vec<&std::ffi::OsStr> = folded
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n),
            _ => None,
        })
        .collect();
    match parts.as_slice() {
        [proc_dir, pid, rest @ ..] if *proc_dir == "proc" => {
            let is_process = *pid == "self"
                || *pid == "thread-self"
                || pid
                    .to_str()
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            // `task/<tid>/` is the same process view, one level down.
            let rest = match rest {
                [task, _tid, inner @ ..] if *task == "task" => inner,
                _ => rest,
            };
            is_process
                && rest
                    .first()
                    .is_some_and(|name| PROCESS_SECRETS.contains(&name.to_str().unwrap_or("")))
        }
        [dev, fd, ..] if *dev == "dev" && *fd == "fd" => true,
        [dev, name] if *dev == "dev" => *name == "stdin" || *name == "stdout" || *name == "stderr",
        _ => false,
    }
}

/// R-27(2): the first process-private place ([`is_process_private`]) that opening `path` passes through, walked one
/// component at a time with each symlink expanded where it stands, as `open(2)` does. Following a link only to its
/// end loses the hop: `ws/key -> /proc/self/fd/3` ends at the descriptor's file. A link inside a private place is
/// never read (the place is returned first). A relative `path` is never private (callers pass absolute forms).
///
/// R-41: the walk is a second resolver, so it allows only what it resolved to the file the kernel opens. `.` is a no-op;
/// a component that is not found ends the walk; any other step error (`ENAMETOOLONG`, `EACCES`, `ENOTDIR`, a loop) is an
/// error; and the walk's file must have the device and inode of `metadata(path)`, or both must be not found (a
/// not-yet-existing Edit target). Every error is a refusal at the callers.
pub fn private_link_hop(
    path: &Path,
    remote_roots: &RemoteRoots,
) -> std::io::Result<Option<PathBuf>> {
    const MAX_LINKS: usize = 40;
    if !path.is_absolute() {
        return Ok(None);
    }
    #[cfg(windows)]
    if matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) {
        return Ok(dunce::canonicalize(path)
            .ok()
            .filter(|physical| remote_roots.covers(physical)));
    }
    // Components still to walk, the next on top.
    let mut todo: Vec<PathBuf> = path
        .components()
        .rev()
        .map(|c| c.as_os_str().into())
        .collect();
    let mut at = PathBuf::new();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        if part.as_os_str() == "." {
            continue;
        }
        if part.as_os_str() == ".." {
            // `at` is physical (links expanded), so `..` is its real parent.
            at.pop();
            continue;
        }
        let next = at.join(&part);
        if is_process_private(&next) || remote_roots.covers(&next) {
            return Ok(Some(next));
        }
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(std::io::Error::other("too many levels of symbolic links"));
                }
                // A relative target is relative to the link's directory; an absolute one replaces it.
                let target = at.join(std::fs::read_link(&next)?);
                todo.extend(target.components().rev().map(|c| c.as_os_str().into()));
                at = PathBuf::new();
            }
            Ok(_) => at = next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return same_file_as_kernel(None, path);
            }
            Err(error) => return Err(error),
        }
    }
    same_file_as_kernel(Some(&at), path)
}

/// R-41: `Ok(None)` when the walk's file (`None`: not found) is the file `metadata(path)` resolves, by device and inode;
/// an error on a mismatch, on not found on one side only, or on any other error.
fn same_file_as_kernel(walked: Option<&Path>, path: &Path) -> std::io::Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |p: Option<&Path>| match p.map(std::fs::metadata) {
            Some(Ok(meta)) => Ok(Some((meta.dev(), meta.ino()))),
            Some(Err(error)) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(None),
        };
        if id(walked)? != id(Some(path))? {
            return Err(std::io::Error::other(
                "the path resolves to a different file than the kernel opens",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (walked, path);
    Ok(None)
}

/// Whether a walk of `root` can reach process-private files: `root`, lexically or canonicalized (a symlink to
/// `/proc` counts), is equal to, an ancestor of, or inside a [`PROCESS_ROOTS`] entry (`/proc/self` is walkable now
/// that only its secret entries are denied).
fn reaches_process_root(root: &Path) -> bool {
    let lexical = fold_lexically(root);
    let canonical = dunce::canonicalize(root).ok();
    PROCESS_ROOTS.iter().any(|p| {
        let p = Path::new(p);
        let near = |r: &Path| p.starts_with(r) || r.starts_with(p);
        near(&lexical) || canonical.as_ref().is_some_and(|c| near(c))
    })
}

impl ResultFilter {
    /// `root` is the path the search walks (absolute, or relative to `cwd`).
    pub fn new(cwd: &Path, root: &Path, globs: &[String]) -> Self {
        let search = cwd.join(root);
        let lexical = fold_lexically(&search);
        let canonical = dunce::canonicalize(&search).ok();
        let mut reach = vec![lexical.as_path()];
        reach.extend(canonical.as_deref());
        let remote_roots = RemoteRoots::resolve().reached_from(&reach);
        Self {
            filter: ReadDenyFilter::new(cwd, globs),
            cwd: cwd.to_path_buf(),
            dirs: Default::default(),
            process_root: reaches_process_root(&search),
            remote_roots,
        }
    }

    /// Whether anything can be denied: a rule exists, or the walk can reach process-private files.
    pub fn is_active(&self) -> bool {
        self.filter.is_some() || self.process_root || !self.remote_roots.is_empty()
    }

    /// Whether the result file `path` (absolute, or relative to the cwd) is denied.
    pub fn denies(&mut self, path: &Path) -> bool {
        if !self.is_active() {
            return false;
        }
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        let judge = |filter: &Option<ReadDenyFilter>, p: &Path| {
            (self.process_root && is_process_private(p))
                || self.remote_roots.covers(p)
                || filter.as_ref().is_some_and(|f| f.denies(p, false))
        };
        if judge(&self.filter, &abs) {
            return true;
        }
        // Fail closed: a result whose parent or name cannot be resolved cannot be judged by where it really is.
        let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
            return true;
        };
        let canonical = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| dunce::canonicalize(parent).ok())
            .clone();
        match canonical {
            Some(dir) => judge(&self.filter, &dir.join(name)),
            None => true,
        }
    }

    /// [`Self::denies`] for the raw bytes of a path ripgrep printed.
    pub fn denies_bytes(&mut self, path: &[u8]) -> bool {
        #[cfg(unix)]
        let p = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(path))
        };
        #[cfg(not(unix))]
        let p = PathBuf::from(String::from_utf8_lossy(path).into_owned());
        self.denies(&p)
    }
}

/// A streaming post-filter over `rg --files --null` (the glob tool's file listing): records are one path each, NUL
/// terminated, and ripgrep prints no notice into that stream, so there is nothing to mis-attribute. It drops every
/// denied path and re-emits the rest as `path\n`. (Searches use [`crate::util::rg_json::RgJsonStream`] instead.)
#[derive(Debug)]
pub struct RgNullStream {
    results: ResultFilter,
    buf: Vec<u8>,
}

impl RgNullStream {
    pub fn new_files(results: ResultFilter) -> Self {
        Self {
            results,
            buf: Vec::new(),
        }
    }

    /// Whether any rule exists (otherwise the caller should not ask ripgrep for `--null`).
    pub fn is_active(&self) -> bool {
        self.results.is_active()
    }

    /// Feed a chunk of ripgrep output; returns the bytes to show so far.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(rel) = self.buf[start..].iter().position(|b| *b == 0) {
            let path = &self.buf[start..start + rel];
            if !self.results.denies_bytes(path) {
                out.extend_from_slice(path);
                out.push(b'\n');
            }
            start += rel + 1;
        }
        // One drain for the whole chunk, not one per record.
        self.buf.drain(..start);
        out
    }

    /// The end of the output (an unterminated tail is never a complete record, so it is dropped).
    pub fn finish(&mut self) -> Vec<u8> {
        self.buf.clear();
        Vec::new()
    }
}

/// Whether a search rooted at the explicit `path` is refused: a Read-deny rule covers it (as written, or through a symlink).
/// Ripgrep reads a file it is given even when a `--glob !` exclude names it, so the grep tools check before it runs.
pub async fn explicit_search_path_denied(cwd: &Path, globs: &[String], path: &Path) -> bool {
    let remote_roots = RemoteRoots::resolve();
    if remote_roots.covers(path)
        || private_link_hop(path, &remote_roots)
            .is_ok_and(|hop| hop.as_deref().is_some_and(|hop| remote_roots.covers(hop)))
    {
        return true;
    }
    let Some(filter) = ReadDenyFilter::new(cwd, globs) else {
        return false;
    };
    let is_dir = path.is_dir();
    // Also with `.` / `..` collapsed: the tools hand ripgrep the path as it is, this only widens the refusal.
    if filter.denies(path, is_dir) || filter.denies(&path.components().collect::<PathBuf>(), is_dir)
    {
        return true;
    }
    match crate::util::fs::try_canonicalize(path).await {
        Ok(physical) => filter.denies(&physical, is_dir),
        // Fail closed: an existing entry (a link included) that cannot be resolved cannot be judged by where it leads.
        Err(_) => path.symlink_metadata().is_ok(),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;

    /// [`super::private_link_hop`] with this process's Remote roots, resolved as one decision resolves them.
    fn private_link_hop(path: &Path) -> std::io::Result<Option<PathBuf>> {
        super::private_link_hop(path, &RemoteRoots::resolve())
    }

    #[test]
    fn parent_searches_filter_both_remote_stores() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "util::read_deny::tests::parent_searches_filter_both_remote_stores",
        ) else {
            return;
        };
        let parent = home.parent().unwrap();
        let ordinary = home.join("ordinary");
        std::fs::write(&ordinary, "fixture").unwrap();
        let mut filter = ResultFilter::new(parent, parent, &[]);
        assert!(filter.is_active());
        assert!(!filter.denies(&ordinary));
        for dir in [
            fuigo_config::REMOTE_PAIRING_DIR,
            fuigo_config::REMOTE_AUTH_DIR,
        ] {
            let path = home.join(dir);
            std::fs::create_dir(&path).unwrap();
            let secret = path.join("record");
            std::fs::write(&secret, "synthetic").unwrap();
            assert!(filter.denies(&secret));
        }
    }

    /// R-396: with the case rule of macOS and Windows on, a store is refused in any letter case before it exists, as
    /// written, through a symlink in the workspace and through `..` (lexical, and physical after a link); a parent
    /// search filters a case-variant store; ordinary names and look-alike folders are not refused.
    #[cfg(unix)]
    #[test]
    fn remote_stores_are_refused_in_any_letter_case_before_they_exist() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "util::read_deny::tests::remote_stores_are_refused_in_any_letter_case_before_they_exist",
        ) else {
            return;
        };
        fold_store_case_for_tests();
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(home.join("sub")).unwrap();
        std::os::unix::fs::symlink(&home, ws.join("home")).unwrap();
        std::os::unix::fs::symlink(home.join("sub"), ws.join("deep")).unwrap();
        let remote = RemoteRoots::resolve();
        let refused = |path: &Path| {
            remote.covers(path)
                || super::private_link_hop(path, &remote)
                    .is_ok_and(|hop| hop.is_some_and(|hop| remote.covers(&hop)))
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for rel in [
            "AUTH-REMOTE/credentials.json",
            "REMOTE/host_key",
            "Remote/devices.json",
            "Auth-Remote",
        ] {
            let first = rel.split('/').next().unwrap();
            assert!(!home.join(first).exists(), "{rel}");
            for path in [
                home.join(rel),
                home.join("sub/..").join(rel),
                ws.join("home").join(rel),
                ws.join("deep/..").join(rel),
            ] {
                assert!(refused(&path), "{}", path.display());
                assert!(
                    rt.block_on(explicit_search_path_denied(&ws, &[], &path)),
                    "{}",
                    path.display()
                );
            }
        }
        for rel in [
            "remotes/x",
            "remote-other/x",
            "sub/remote/x",
            "Auth-Remote2",
        ] {
            assert!(!refused(&home.join(rel)), "{rel}");
        }
        assert!(!refused(&ws.join("REMOTE/host_key")));
        // A store created under another letter case is the store on those volumes: a parent search filters it.
        let mut filter = ResultFilter::new(&ws, Path::new("home"), &[]);
        assert!(filter.is_active());
        for rel in ["REMOTE/host_key", "Auth-Remote/credentials.json"] {
            let path = home.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "synthetic").unwrap();
            assert!(filter.denies(&ws.join("home").join(rel)), "{rel}");
            assert!(filter.denies(&path), "{rel}");
        }
        assert!(!filter.denies(&ws.join("home/sub")));
    }

    #[test]
    fn path_under_compares_whole_components_and_folds_case_on_request() {
        let root = Path::new("/h/.fuigo/auth-remote");
        for fold_case in [false, true] {
            assert!(path_under(root, root, fold_case));
            assert!(path_under(
                root,
                Path::new("/h/.fuigo/auth-remote/x"),
                fold_case
            ));
            assert!(!path_under(
                root,
                Path::new("/h/.fuigo/auth-remote2/x"),
                fold_case
            ));
            assert!(!path_under(root, Path::new("/h/.fuigo"), fold_case));
            assert!(!path_under(root, Path::new("/h/.FUIGO/remote"), fold_case));
        }
        for path in ["/h/.fuigo/AUTH-REMOTE/x", "/H/.Fuigo/Auth-Remote"] {
            assert!(path_under(root, Path::new(path), true), "{path}");
            assert!(!path_under(root, Path::new(path), false), "{path}");
        }
    }

    fn filter(cwd: &str, globs: &[&str]) -> ReadDenyFilter {
        ReadDenyFilter::new(
            Path::new(cwd),
            &globs.iter().map(|g| g.to_string()).collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn an_absolute_rule_is_applied_in_the_policy_path_form() {
        let f = filter("/abs/proj", &["/abs/proj/secrets/**"]);
        assert!(f.denies(Path::new("secrets/key"), false));
        assert!(f.denies(Path::new("/abs/proj/secrets/key"), false));
        assert!(
            f.denies(Path::new("secrets"), true),
            "a directory every child of which is denied is hidden"
        );
        assert!(!f.denies(Path::new("src/a.rs"), false));
    }

    #[test]
    fn a_sibling_with_a_common_prefix_is_not_denied() {
        let f = filter("/a", &["/a/secret/**"]);
        assert!(!f.denies(Path::new("/a/secrets-public/x"), false));
        assert!(!f.denies(Path::new("/a/secrets-public"), true));
        assert!(f.denies(Path::new("/a/secret/x"), false));
    }

    #[test]
    fn a_bare_name_denies_only_that_exact_path_like_the_policy() {
        let f = filter("/w", &["secret"]);
        assert!(
            f.denies(Path::new("secret"), false),
            "the path `secret` is denied"
        );
        assert!(
            !f.denies(Path::new("secret/notes.txt"), false),
            "the policy allows a Read of secret/notes.txt"
        );
        assert!(
            !f.denies(Path::new("secret"), true),
            "a directory is visible when only some names inside are denied"
        );
    }

    #[test]
    fn a_directory_is_pruned_only_when_everything_below_is_denied() {
        for (rule, pruned) in [
            ("dir/**", true),
            ("dir/x", false),
            ("dir/*", false),
            ("dir/*.pem", false),
            ("**/x", false),
        ] {
            let f = filter("/w", &[rule]);
            assert_eq!(f.denies(Path::new("dir"), true), pruned, "rule {rule}");
        }
        let f = filter("/w", &["dir/*"]);
        assert!(
            f.denies(Path::new("dir/a.txt"), false) && !f.denies(Path::new("dir/sub/a.txt"), false)
        );
    }

    #[test]
    fn totality_is_decided_from_the_rule_text_and_implies_every_child_is_denied() {
        let cases = [
            ("secrets/**", "secrets", true),
            ("secrets/**/*", "secrets", true),
            ("/w/secrets/**", "secrets", true),
            ("./secrets/**", "secrets", true),
            ("secrets/**", "secrets/sub", true),
            ("**/secrets/**", "secrets", true),
            ("**/secrets/**", "a/secrets", true),
            ("*", "secrets", true),
            ("secrets/**/", "secrets", false),
            ("**/*[0-9]", "src", false),
            ("**/[!.]*", "src", false),
            ("secrets/*/**", "secrets", false),
            ("secrets/**/*.md", "secrets", false),
            ("sec*/**", "secrets", false),
            ("secrets/**", "secrets-public", false),
            ("**/secrets/**", "other", false),
        ];
        for (rule, dir, pruned) in cases {
            let f = filter("/w", &[rule]);
            assert_eq!(
                f.denies(Path::new(dir), true),
                pruned,
                "rule {rule} dir {dir}"
            );
            if pruned {
                // Soundness: a pruned directory hides nothing the matcher allows.
                for child in ["a", ".hidden", "a/b", "a/.b/c.md", "x.rs"] {
                    assert!(
                        f.denies(&Path::new(dir).join(child), false),
                        "{rule}: child {child} of {dir} must be denied"
                    );
                }
            }
        }
    }

    #[test]
    fn a_result_that_cannot_be_resolved_is_dropped_when_rules_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::write(cwd.join("ok.txt"), "x").unwrap();
        let mut rf = ResultFilter::new(&cwd, &cwd, &["secrets/**".to_string()]);
        assert!(
            !rf.denies(Path::new("ok.txt")),
            "a resolvable allowed file is kept"
        );
        assert!(
            rf.denies(Path::new("no-such-dir/ok.txt")),
            "an unresolvable parent is dropped"
        );
        assert!(
            rf.denies(Path::new("/")),
            "a path with no parent or name is dropped"
        );
        let mut none = ResultFilter::new(&cwd, &cwd, &[]);
        assert!(
            !none.denies(Path::new("no-such-dir/ok.txt")),
            "no rules: nothing is dropped"
        );
    }

    /// A rule written through a symlink (`<base>/link/secrets/**`) also hides the physical path (`<base>/real/secrets/key`)
    /// only if its alias was resolved. When the resolution does not finish inside the budget the answer is unknown, and
    /// an unknown must fail closed: previously it was read as "no alias" and a denied file was printed (seen once in a
    /// whole-crate run on a saturated host: the count mode listed `secrets/key_material.txt` while the other modes hid it).
    #[cfg(unix)]
    #[test]
    fn an_alias_that_cannot_be_resolved_in_time_fails_closed() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(base.join("real/secrets")).unwrap();
        std::fs::write(base.join("real/secrets/key"), "k").unwrap();
        std::fs::write(base.join("real/public.txt"), "p").unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let rule = vec![format!("{}/link/secrets/**", base.display())];
        let secret = base.join("real/secrets/key");
        let public = base.join("real/public.txt");

        // Resolved: the physical spelling is hidden, the sibling is not.
        let f = ReadDenyFilter::new_with(
            &base,
            &rule,
            Duration::from_secs(60),
            physical_alias_resolution_bounded,
        )
        .unwrap();
        assert!(
            f.denies(&secret, false),
            "resolved alias hides the physical path"
        );
        assert!(
            !f.denies(&public, false),
            "resolved alias leaves the sibling"
        );

        // The resolver ran out of time, or another one is still parked: unknown, so everything is denied.
        let f = ReadDenyFilter::new_with(&base, &rule, Duration::from_secs(60), |_, _, _| {
            AliasResolution::Unresolved
        })
        .unwrap();
        assert!(
            f.denies(&secret, false),
            "unresolved alias must not let the physical path through"
        );
        assert!(
            f.denies(&public, false),
            "unresolved alias fails closed for every path"
        );
        assert!(
            f.denies(&base.join("real/secrets"), true),
            "and for directories"
        );

        // A budget already spent before a rule is reached is the same unknown.
        let f = ReadDenyFilter::new_with(&base, &rule, Duration::ZERO, |_, _, _| {
            unreachable!("no budget left")
        })
        .unwrap();
        assert!(
            f.denies(&secret, false),
            "spent budget must not let the physical path through"
        );

        // A rule with nothing to alias is not an unknown: the rest of the tree stays visible.
        let f = ReadDenyFilter::new_with(&base, &rule, Duration::from_secs(60), |_, _, _| {
            AliasResolution::NoAlias
        })
        .unwrap();
        assert!(!f.denies(&public, false), "NoAlias is a known answer");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_root_is_judged_by_its_canonical_place() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(cwd.join("secrets")).unwrap();
        std::fs::write(cwd.join("secrets/key"), "k").unwrap();
        std::os::unix::fs::symlink(cwd.join("secrets"), cwd.join("alias")).unwrap();
        let f = filter(cwd.to_str().unwrap(), &["secrets/**"]);
        // On macOS a folder is also judged by its other names, where its link leads included, so the filter answers as
        // a `Read` of the path does even without a root.
        assert_eq!(
            f.denies(&cwd.join("alias/key"), false),
            cfg!(target_os = "macos"),
            "unrooted, the link hides the place except on macOS"
        );
        let f = f.rooted(&cwd.join("alias"));
        assert!(f.denies(&cwd.join("alias/key"), false));
    }

    /// W-SEC-20 (R-27(2)): the process-private predicate, lexical on absolute paths. A process's secret files and
    /// escape links are private for `self`, `thread-self` and a numeric pid alike; its status-style files, the
    /// directories themselves and the rest of `/proc` are readable.
    #[test]
    fn process_private_predicate_table() {
        let private = [
            "environ",
            "mem",
            "cmdline",
            "root",
            "cwd",
            "fd",
            "exe",
            "map_files",
        ];
        for who in ["self", "thread-self", "4242"] {
            for name in private {
                for tail in ["", "/x"] {
                    let p = format!("/proc/{who}/{name}{tail}");
                    assert!(is_process_private(Path::new(&p)), "{p} is process-private");
                }
                let p = format!("/proc/{who}/task/9/{name}");
                assert!(is_process_private(Path::new(&p)), "{p} is process-private");
            }
            for name in [
                "status",
                "mounts",
                "mountinfo",
                "net/tcp",
                "limits",
                "stat",
                "task",
                "task/9/status",
            ] {
                let p = format!("/proc/{who}/{name}");
                assert!(!is_process_private(Path::new(&p)), "{p} is readable");
            }
        }
        for p in [
            "/dev/fd/3",
            "/dev/stdin",
            "/proc/self/../self/environ",
            "/proc/4242/root/etc/passwd",
        ] {
            assert!(is_process_private(Path::new(p)), "{p} is process-private");
        }
        for p in [
            "/proc",
            "/proc/cpuinfo",
            "/proc/mounts",
            "/etc/mtab",
            "/proc/net/tcp",
            "/proc/self",
            "/proc/1234",
            "/proc/self/status",
            "src/environ",
            "/work/docs/proc/123/x",
        ] {
            assert!(!is_process_private(Path::new(p)), "{p} is readable");
        }
        // A Windows drive or UNC path is never `/proc` or `/dev` (`C:\dev\fd` is an ordinary folder).
        #[cfg(windows)]
        for p in [
            r"C:\dev\fd\x",
            r"C:\dev\stdin",
            r"C:\proc\1234\cwd\x",
            r"\\srv\share\dev\fd",
        ] {
            assert!(!is_process_private(Path::new(p)), "{p} is readable");
        }
    }

    /// W-SEC-20: a search rooted at or above `/proc` filters process-private results with no rules; any other root
    /// with no rules stays inactive (no per-file work). Linux only: elsewhere `/proc` does not exist, so its paths
    /// cannot be canonicalized and are dropped (fail closed).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_reaching_proc_filters_process_files_without_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(tmp.path()).unwrap();
        assert!(!ResultFilter::new(&cwd, &cwd, &[]).is_active());
        assert!(!ResultFilter::new(&cwd, Path::new("/usr"), &[]).is_active());
        for root in ["/proc", "/", "/proc/../proc"] {
            let mut rf = ResultFilter::new(&cwd, Path::new(root), &[]);
            assert!(rf.is_active(), "{root}");
            assert!(rf.denies(Path::new("/proc/self/environ")), "{root}");
            assert!(!rf.denies(Path::new("/proc/cpuinfo")), "{root}");
        }
        // R-27(2): a root inside `/proc` walks private files too, so it filters; their status files pass.
        for root in ["/proc/self", "/proc/4242", "/proc/self/task"] {
            let mut rf = ResultFilter::new(&cwd, Path::new(root), &[]);
            assert!(rf.is_active(), "{root}");
            assert!(rf.denies(Path::new("/proc/self/environ")), "{root}");
            assert!(!rf.denies(Path::new("/proc/self/status")), "{root}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/proc", cwd.join("proclink")).unwrap();
            let rf = ResultFilter::new(&cwd, Path::new("proclink"), &[]);
            assert!(rf.is_active(), "a symlink to /proc counts");
        }
    }

    /// R-27(2): a link is judged at every hop as `open(2)` walks it; `/etc/mtab` and `/proc/self/status` pass through
    /// `/proc/self` and stay readable, and a loop is an error (the caller fails closed).
    #[cfg(target_os = "linux")]
    #[test]
    fn private_link_hop_judges_every_hop() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(ws.join("d")).unwrap();
        symlink("/proc/self/fd/0", ws.join("key")).unwrap();
        symlink("../../../../../../../../../../proc/self", ws.join("d/up")).unwrap();
        symlink("/proc/self", ws.join("me")).unwrap();
        symlink("loop", ws.join("loop")).unwrap();
        for p in ["key", "key/x", "d/up/environ", "d/up/fd/1", "me/map_files"] {
            let hop = private_link_hop(&ws.join(p)).unwrap();
            assert!(hop.is_some_and(|h| is_process_private(&h)), "{p}");
        }
        for p in ["/etc/mtab", "/proc/self/status", "/proc/net/tcp"] {
            assert_eq!(private_link_hop(Path::new(p)).unwrap(), None, "{p}");
        }
        for p in ["me/status", "d", "missing/x", "relative"] {
            let path = if p == "relative" {
                PathBuf::from(p)
            } else {
                ws.join(p)
            };
            assert_eq!(private_link_hop(&path).unwrap(), None, "{p}");
        }
        assert!(private_link_hop(&ws.join("loop")).is_err());
    }

    /// Whether [`private_link_hop`] refuses `path`: a private hop, or an error (the callers fail closed).
    #[cfg(target_os = "linux")]
    fn hop_refuses(path: &Path) -> bool {
        !matches!(private_link_hop(path), Ok(None))
    }

    /// `ws/l17`, a short spelling of a real directory about 4,270 bytes below `ws`: `lK -> l(K-1)/<250 bytes>`, and every
    /// directory is made through a short spelling, so no syscall sees a long path.
    #[cfg(target_os = "linux")]
    fn deep_dir(ws: &Path) -> PathBuf {
        let name = "n".repeat(250);
        std::fs::create_dir(ws.join("d")).unwrap();
        std::os::unix::fs::symlink("d", ws.join("l0")).unwrap();
        for k in 1..=17 {
            std::fs::create_dir(ws.join(format!("l{}", k - 1)).join(&name)).unwrap();
            std::os::unix::fs::symlink(format!("l{}/{name}", k - 1), ws.join(format!("l{k}")))
                .unwrap();
        }
        ws.join("l17")
    }

    /// R-41 allow side: ordinary spellings resolve to the kernel's file and pass, including R-27's readable `/proc`
    /// files (checked many times, since the device and inode are compared on every call). A not-yet-existing Edit
    /// target passes (not found on both sides); a path the kernel resolves elsewhere (`ns/*` magic links) and a step
    /// error (`ENOTDIR`) are refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_walk_agrees_with_the_kernel_on_ordinary_paths() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(ws.join("a")).unwrap();
        std::fs::write(ws.join("a/c"), "x").unwrap();
        std::fs::write(ws.join("b"), "x").unwrap();
        symlink("b", ws.join("link")).unwrap();
        symlink(ws.join("a"), ws.join("dirlink")).unwrap();
        symlink("nowhere", ws.join("link-to-nowhere")).unwrap();
        for p in [
            "./a/../b",
            "a/./c",
            "link",
            "dirlink/c",
            "dirlink/../b",
            "new.txt",
            "newdir/new.txt",
            "link-to-nowhere/x",
        ] {
            let path = PathBuf::from(format!("{}/{p}", ws.display()));
            assert!(
                matches!(private_link_hop(&path), Ok(None)),
                "{p}: {:?}",
                private_link_hop(&path)
            );
        }
        for _ in 0..2000 {
            for p in [
                "/etc/mtab",
                "/proc/mounts",
                "/proc/self/status",
                "/proc/net/tcp",
            ] {
                assert!(
                    !Path::new(p).exists() || matches!(private_link_hop(Path::new(p)), Ok(None)),
                    "{p}: {:?}",
                    private_link_hop(Path::new(p))
                );
            }
        }
        assert!(private_link_hop(Path::new("/proc/self/ns/net")).is_err());
        assert!(private_link_hop(&ws.join("b/x")).is_err());
    }

    /// `p` spelled for a link in the real directory `from` (absolute when `abs`): absolute, relative up to the root (with
    /// extra `..` there), or relative below `from`. Detours are added only where the prefix is a real directory, and
    /// each leaves the kernel where it was: `.`, `<child>/..`, `<link to a grandchild>/../..` (a `..` right after a
    /// directory link, which a lexical fold gets wrong), and `/usr/./..` or `..` at the root.
    #[cfg(target_os = "linux")]
    fn spell(
        rng: &mut impl FnMut(usize) -> usize,
        dirs: &[PathBuf],
        ups: &std::collections::HashMap<PathBuf, String>,
        from: &Path,
        p: &Path,
        abs: bool,
    ) -> String {
        let root = Path::new("/");
        let (mut out, mut at, rest) = match if abs { 0 } else { rng(3) } {
            2 if p.starts_with(from) && p != from => (
                String::new(),
                from.to_path_buf(),
                p.strip_prefix(from).unwrap(),
            ),
            1 => (
                "../".repeat(from.components().count() - 1 + rng(3)),
                root.to_path_buf(),
                p.strip_prefix(root).unwrap(),
            ),
            _ => (
                "/".to_string(),
                root.to_path_buf(),
                p.strip_prefix(root).unwrap(),
            ),
        };
        for name in rest.components() {
            let children: Vec<&PathBuf> = dirs
                .iter()
                .filter(|d| d.parent() == Some(at.as_path()))
                .collect();
            match rng(5) {
                0 => out.push_str("./"),
                1 if !children.is_empty() => {
                    let child = children[rng(children.len())].file_name().unwrap();
                    out.push_str(&format!("{}/../", child.to_str().unwrap()));
                }
                1 if at == root => out.push_str("usr/./../"),
                2 if ups.contains_key(&at) => out.push_str(&format!("{}/../../", ups[&at])),
                2 if at == root => out.push_str("../"),
                _ => {}
            }
            out.push_str(name.as_os_str().to_str().unwrap());
            out.push('/');
            at.push(name);
        }
        out.pop();
        out
    }

    /// R-41 acceptance: seeded random chains of one to four links (relative and absolute targets, the detours of
    /// [`spell`], long names) ending at a target picked from a private or a non-private set, so each case is labelled
    /// at construction, and the label is checked against the kernel (the query and the target have the same `metadata`).
    /// Every private case is refused and every other case is allowed. Some private cases put the last link in a
    /// directory past PATH_MAX; non-private cases stay under it, since a physical path past it is refused whatever it
    /// reaches (rule 2).
    #[cfg(target_os = "linux")]
    #[test]
    fn generated_link_chains_are_refused_exactly_when_they_reach_a_private_place() {
        use std::os::unix::fs::{MetadataExt, symlink};
        use std::os::unix::io::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        let deep = deep_dir(&ws);
        let mut state: u64 = 0x5EC_4EAD_0041;
        let mut rng = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        // Real directories only, some with long names, each holding a file `f`.
        let mut dirs = vec![ws.clone()];
        std::fs::write(ws.join("f"), "x").unwrap();
        for i in 0..16 {
            let parent = dirs[rng(dirs.len())].clone();
            let parent = if parent.as_os_str().len() > 900 {
                ws.clone()
            } else {
                parent
            };
            let dir = parent.join(format!("d{i}{}", "x".repeat([0, 40, 180][rng(3)])));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("f"), "x").unwrap();
            dirs.push(dir);
        }
        let mut ups = std::collections::HashMap::new();
        for (i, d) in dirs.iter().enumerate() {
            let grand = dirs
                .iter()
                .find(|g| g.parent().and_then(Path::parent) == Some(d.as_path()));
            if let Some(g) = grand {
                symlink(g.strip_prefix(d).unwrap(), d.join(format!("s{i}"))).unwrap();
                ups.insert(d.clone(), format!("s{i}"));
            }
        }
        let gone = std::fs::File::create(ws.join("gone")).unwrap();
        std::fs::remove_file(ws.join("gone")).unwrap();
        let fd = gone.as_raw_fd().to_string();
        // (directory, name in it): a link reaches the directory or the file; `/dev/fd` and `/proc/net` are links.
        let private: Vec<(PathBuf, &str)> = [
            ("/proc/self", "environ"),
            ("/proc/self", "cmdline"),
            ("/proc/self/fd", fd.as_str()),
            ("/proc/thread-self", "cwd"),
            ("/proc/self/root", "etc"),
            ("/dev/fd", fd.as_str()),
        ]
        .into_iter()
        .map(|(d, n)| (PathBuf::from(d), n))
        .collect();
        let mut benign: Vec<(PathBuf, &str)> = [
            ("/proc/self", "status"),
            ("/proc", "cpuinfo"),
            ("/proc/net", "dev"),
            ("/etc", "mtab"),
        ]
        .into_iter()
        .map(|(d, n)| (PathBuf::from(d), n))
        .collect();
        benign.extend(
            dirs.iter()
                .flat_map(|d| [(d.clone(), "f"), (d.clone(), "missing")]),
        );
        benign.push((ws.join("nowhere"), "f"));
        // The kernel now and then answers ELOOP for a path of more than 20 links (a restarted lookup keeps the link count), so the
        // lookup is repeated while that is the error; any other error is the answer.
        let id = |p: &Path| {
            for _ in 0..100 {
                match std::fs::metadata(p) {
                    Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {}
                    other => return other.ok().map(|m| (m.dev(), m.ino())),
                }
            }
            None
        };
        let mut counts = [0usize; 3];
        for case in 0..400 {
            let is_private = rng(2) == 0;
            let set = if is_private { &private } else { &benign };
            let (dir, name) = set[rng(set.len())].clone();
            let (end, suffix) = if rng(2) == 0 {
                (dir.clone(), format!("/{name}"))
            } else {
                (dir.join(name), String::new())
            };
            // Built from the last link back; `next` is what the next link made points to.
            let mut next = end;
            let mut past_path_max = false;
            for j in (0..1 + rng(4)).rev() {
                let in_deep = is_private && !past_path_max && rng(5) == 0;
                past_path_max |= in_deep;
                let home = if in_deep {
                    deep.clone()
                } else {
                    dirs[rng(dirs.len())].clone()
                };
                let link = home.join(format!("k{case}_{j}{}", "y".repeat([0, 200][rng(2)])));
                let target = if in_deep {
                    next.display().to_string()
                } else {
                    spell(&mut rng, &dirs, &ups, &home, &next, false)
                };
                symlink(&target, &link).unwrap();
                next = link;
            }
            let query = PathBuf::from(spell(&mut rng, &dirs, &ups, &ws, &next, true) + &suffix);
            assert_eq!(
                id(&query),
                id(&dir.join(name)),
                "case {case}: label: {query:?}"
            );
            let hop = private_link_hop(&query);
            match (is_private, &hop) {
                (true, Ok(Some(h))) if is_process_private(h) => {}
                (true, Err(_)) if past_path_max => {}
                (false, Ok(None)) => {}
                _ => panic!("case {case} (private {is_private}): {query:?}: {hop:?}"),
            }
            counts[usize::from(is_private)] += 1;
            counts[2] += usize::from(past_path_max);
        }
        assert!(counts.iter().all(|&n| n >= 20), "{counts:?}");
    }

    /// R-41 (Fable and Astra R2 High): a short spelling whose physical path passes PATH_MAX. The kernel resolves each
    /// link relative to its directory and never builds the long path, so it opens the private file; the walk's `lstat`
    /// of the physical prefix gets `ENAMETOOLONG`, which is a refusal, never "not private".
    #[cfg(target_os = "linux")]
    #[test]
    fn a_physical_path_past_path_max_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        let key = deep_dir(&ws).join("key");
        std::os::unix::fs::symlink("/proc/self/environ", &key).unwrap();
        assert!(
            std::fs::read(&key).is_ok(),
            "the kernel opens the short spelling"
        );
        assert!(hop_refuses(&key), "{:?}", private_link_hop(&key));
    }

    /// R-41 (Grok R2 High): a link target with `.` before `..` (`/usr/./../proc/self/fd/N` of an unlinked file), and a
    /// long `.` chain. The kernel treats `.` as a no-op and opens the descriptor's file; so must the walk.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dot_before_dot_dot_in_a_link_is_walked_as_the_kernel_does() {
        use std::os::unix::fs::symlink;
        use std::os::unix::io::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        let ws = dunce::canonicalize(tmp.path()).unwrap();
        let gone = std::fs::File::create(ws.join("gone")).unwrap();
        std::fs::remove_file(ws.join("gone")).unwrap();
        let fd = gone.as_raw_fd();
        std::fs::create_dir(ws.join("d")).unwrap();
        let dots = "./".repeat(600);
        let ups = "../".repeat(40);
        for (name, target) in [
            ("abs", format!("/usr/./../proc/self/fd/{fd}")),
            ("rel", format!("d/./../{ups}proc/./self/./fd/{fd}")),
            (
                "dots",
                format!("/{dots}usr/{dots}../{dots}proc/self/fd/{fd}"),
            ),
        ] {
            symlink(&target, ws.join(name)).unwrap();
            let link = ws.join(name);
            assert!(std::fs::read(&link).is_ok(), "{name}: the kernel opens it");
            assert!(hop_refuses(&link), "{name}: {:?}", private_link_hop(&link));
        }
    }
}

/// P198 round 2: one fixture and one set of assertions that every walker and every search tool is run against, so the
/// three `list_dir` walkers and the three grep tools are held to the same contract through their own tool entry points.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(all(test, unix))]
pub(crate) mod fixture {
    use std::future::Future;
    use std::path::PathBuf;

    pub(crate) struct Tree {
        _tmp: tempfile::TempDir,
        pub base: PathBuf,
        pub proj: PathBuf,
        pub link: PathBuf,
    }

    /// `base/proj` holds `secrets/key_material.txt`, `secret/notes.txt`, `secrets-public/x.txt`, `public.txt`, the
    /// links `alias -> secrets` and `keylink -> secrets/key_material.txt`; `base/link -> proj`; `base/other/outside.txt`.
    pub(crate) fn tree() -> Tree {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let proj = base.join("proj");
        for (rel, body) in [
            ("proj/secrets/key_material.txt", "FAKE_SECRET\n"),
            ("proj/secret/notes.txt", "FAKE_NOTES\n"),
            ("proj/secrets-public/x.txt", "FAKE_SIBLING\n"),
            ("proj/public.txt", "FAKE_PUBLIC\n"),
            ("other/outside.txt", "FAKE_OUTSIDE\n"),
        ] {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        std::os::unix::fs::symlink("secrets", proj.join("alias")).unwrap();
        std::os::unix::fs::symlink("secrets/key_material.txt", proj.join("keylink")).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&proj, &link).unwrap();
        Tree {
            _tmp: tmp,
            base,
            proj,
            link,
        }
    }

    /// The lines of a search output in a fixed order: ripgrep walks in parallel, so two runs over the same files print
    /// the same lines in different orders.
    pub(crate) fn sorted_lines(out: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort_unstable();
        lines
    }

    /// Whether some line of a listing is exactly the entry `name` (a name, not a substring of a longer one).
    pub(crate) fn has_name(out: &str, name: &str) -> bool {
        out.lines().any(|l| {
            l.trim_start_matches(['-', ' ', '\t'])
                .trim_end_matches('/')
                .trim()
                == name
        })
    }

    /// The `list_dir` contract, run through `list(cwd, directory, deny globs) -> printed listing`.
    pub(crate) async fn check_list<F, Fut>(list: F)
    where
        F: Fn(PathBuf, String, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        let t = tree();
        let abs = |rel: &str| format!("{}/{}", t.proj.display(), rel);
        let ls =
            |cwd: &PathBuf, dir: &str, deny: Vec<String>| list(cwd.clone(), dir.to_string(), deny);

        // Absolute rule on the directory: the directory name and everything under it are gone, siblings stay. Also with the
        // cwd reached through a symlink.
        for cwd in [&t.proj, &t.link] {
            let out = ls(cwd, ".", vec![abs("secrets/**")]).await;
            assert!(
                !out.contains("key_material.txt"),
                "cwd {}: {out}",
                cwd.display()
            );
            assert!(
                !has_name(&out, "secrets"),
                "the denied directory name is hidden, cwd {}: {out}",
                cwd.display()
            );
            assert!(
                has_name(&out, "public.txt")
                    && has_name(&out, "secrets-public")
                    && has_name(&out, "secret"),
                "{out}"
            );
        }
        // Control: no rule shows the name, so the checks above are not vacuous.
        let out = ls(&t.proj, ".", Vec::new()).await;
        assert!(
            has_name(&out, "secrets") && out.contains("key_material.txt"),
            "{out}"
        );
        // A rule outside the cwd neither breaks the listing nor hides anything in it.
        let out = ls(&t.proj, ".", vec![format!("{}/other/**", t.base.display())]).await;
        assert_eq!(out, ls(&t.proj, ".", Vec::new()).await);

        // Bare name `secret`: matches only the path `secret`, so `secret/notes.txt` is readable (see
        // `hub_permission::tests::bare_name_and_sibling_verdicts`) and is therefore listed.
        let out = ls(&t.proj, ".", vec!["secret".to_string()]).await;
        assert!(
            has_name(&out, "notes.txt") && has_name(&out, "secret"),
            "{out}"
        );

        // Symlink root: `alias -> secrets` under `secrets/**` shows no denied name; without the rule it shows them.
        let out = ls(&t.proj, "alias", vec!["secrets/**".to_string()]).await;
        assert!(!out.contains("key_material.txt"), "{out}");
        let out = ls(&t.proj, "alias", Vec::new()).await;
        assert!(out.contains("key_material.txt"), "control: {out}");

        // Siblings with a common prefix are untouched.
        let out = ls(&t.proj, ".", vec!["secret/**".to_string()]).await;
        assert!(
            has_name(&out, "x.txt")
                && out.contains("key_material.txt")
                && !out.contains("notes.txt"),
            "{out}"
        );
        let out = ls(&t.proj, ".", vec!["secrets/**".to_string()]).await;
        assert!(
            has_name(&out, "x.txt")
                && has_name(&out, "notes.txt")
                && !out.contains("key_material.txt"),
            "{out}"
        );
    }

    /// The search contract for a directory root, run through `search(cwd, path, deny globs) -> everything the tool printed`.
    pub(crate) async fn check_grep<F, Fut>(search: F)
    where
        F: Fn(PathBuf, Option<String>, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        let t = tree();
        let abs = |rel: &str| format!("{}/{}", t.proj.display(), rel);
        let run = |cwd: &PathBuf, path: Option<&str>, deny: Vec<String>| {
            search(cwd.clone(), path.map(str::to_string), deny)
        };
        let secret_seen =
            |out: &str| out.contains("key_material.txt") || out.contains("FAKE_SECRET");

        // KNOWN GAP (receipt, Unverified): `t.link` as the cwd is not covered here. ripgrep roots its excludes at the
        // physical cwd, so a search path spelled through the symlink is not read as under it.
        for cwd in [&t.proj] {
            for path in [None, Some("."), Some("secrets"), Some("alias")] {
                let out = run(cwd, path, vec![abs("secrets/**")]).await;
                assert!(
                    !secret_seen(&out),
                    "cwd {} path {path:?}: {out}",
                    cwd.display()
                );
                if path.is_none() || path == Some(".") {
                    assert!(
                        out.contains("public.txt"),
                        "an allowed file is still found, cwd {}: {out}",
                        cwd.display()
                    );
                }
            }
        }
        // Control: with no rule the denied file is found.
        assert!(secret_seen(&run(&t.proj, None, Vec::new()).await));
        // A rule outside the cwd neither breaks the search nor excludes anything in it.
        let out = run(
            &t.proj,
            None,
            vec![format!("{}/other/**", t.base.display())],
        )
        .await;
        assert!(
            secret_seen(&out) && out.contains("public.txt") && !out.contains("outside.txt"),
            "{out}"
        );
        // Bare name `secret`: `secret/notes.txt` is readable, so it is found.
        let out = run(&t.proj, None, vec!["secret".to_string()]).await;
        assert!(out.contains("notes.txt"), "{out}");
        // Siblings with a common prefix are untouched.
        let out = run(&t.proj, None, vec!["secret/**".to_string()]).await;
        assert!(
            out.contains("secrets-public") && secret_seen(&out) && !out.contains("notes.txt"),
            "{out}"
        );
        let out = run(&t.proj, None, vec!["secrets/**".to_string()]).await;
        assert!(
            out.contains("secrets-public") && out.contains("notes.txt") && !secret_seen(&out),
            "{out}"
        );
    }

    /// W-SEC-20: a search that can walk into `/proc` never returns a process's private files. ripgrep skips a file
    /// with a NUL byte during a walk, so `environ` and `cmdline` never match there (probed on Linux; an explicit
    /// `environ` root does match, and the permission gate refuses it). The text files of a process directory do
    /// match: this fixture starts a child through a symlink named with a unique marker, so its `comm` holds the
    /// marker. `search(cwd, root, pattern)` must restrict ripgrep to files named `comm` (so it never reads
    /// `/proc/kcore` or a `pagemap`); the only matching files are the child's. So no private file can match here:
    /// the filter itself is proven by `a_root_reaching_proc_filters_process_files_without_rules`. This proves each
    /// tool walks `/proc` (the child's `comm` is returned) and never follows a workspace link into it.
    #[cfg(target_os = "linux")]
    pub(crate) async fn check_process_roots<F, Fut>(search: F)
    where
        F: Fn(PathBuf, String, String) -> Fut,
        Fut: Future<Output = String>,
    {
        // A walk of `/proc` visits about 1.3M entries (7.7 s on one core of the build box, 0.9 s with rg's threads).
        // One walk at a time per test binary keeps it well inside the tools' 20 s and 30 s timeouts under load, instead
        // of the three tools' tests walking side by side.
        static PROC_WALK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _one_walk = PROC_WALK.lock().await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // `comm` keeps 15 bytes of the executable's name.
        let marker = format!("ws20m{:010}", nanos % 10_000_000_000);
        let tmp = tempfile::TempDir::new().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let sleep = ["/usr/bin/sleep", "/bin/sleep"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
            .unwrap();
        std::os::unix::fs::symlink(sleep, base.join(&marker)).unwrap();
        let mut child = std::process::Command::new(base.join(&marker))
            .arg("120")
            .env_clear()
            .spawn()
            .unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join("plain")).unwrap();
        std::fs::write(repo.join("plain/comm"), format!("{marker}\n")).unwrap();
        std::os::unix::fs::symlink("/proc", base.join("proclink")).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("plain")).unwrap();
        std::fs::write(ws.join("plain/comm"), format!("{marker}\n")).unwrap();
        std::os::unix::fs::symlink(format!("/proc/{}", child.id()), ws.join("link")).unwrap();
        let root = |p: &std::path::Path| p.to_string_lossy().into_owned();
        // Control: the search works and finds the marker in an ordinary file named `comm`.
        let control = search(repo.clone(), root(&repo), marker.clone()).await;
        let leaks = [
            (
                "root /proc",
                search(repo.clone(), "/proc".into(), marker.clone()).await,
            ),
            (
                "root symlink to /proc",
                search(repo.clone(), root(&base.join("proclink")), marker.clone()).await,
            ),
            (
                "workspace with link -> /proc/<pid>",
                search(ws.clone(), root(&ws), marker.clone()).await,
            ),
        ];
        let pid_dir = format!("/{}/", child.id());
        let _ = child.kill();
        let _ = child.wait();
        // A result naming one of the child's secret entries is a leak. An rg error naming another process's file is not
        // a result.
        assert!(
            control.contains("plain/comm"),
            "control: an ordinary comm file is found: {control}"
        );
        for (case, out) in &leaks[..2] {
            // R-27(2): the child's `comm` is a readable status-style file, so a walk of `/proc` returns it.
            assert!(
                out.contains(&format!("{pid_dir}comm")),
                "{case}: the child's comm is found: {out}"
            );
        }
        // The walk of the workspace completes (its own `comm` is found) and does not follow `ws/link`, so the child's
        // files are not reached through it (a following walk either returns them or runs into the whole filesystem
        // through the child's `root` and times out).
        let (case, out) = &leaks[2];
        assert!(
            out.contains("plain/comm") && !out.contains("/link/"),
            "{case}: a workspace link into /proc/<pid> was followed: {out}"
        );
        for (case, out) in leaks {
            for name in super::PROCESS_SECRETS {
                assert!(
                    !out.contains(&format!("{pid_dir}{name}")),
                    "{case}: a process's private file {name} was returned: {out}"
                );
            }
        }
    }

    /// A denied explicit file is refused: no content and, whatever the spelling, not the name it really has.
    pub(crate) async fn check_explicit_file<F, Fut>(search: F)
    where
        F: Fn(PathBuf, String, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        let t = tree();
        let deny = vec!["secrets/**".to_string()];
        let direct = t
            .proj
            .join("secrets/key_material.txt")
            .to_string_lossy()
            .into_owned();
        let via_link = t.proj.join("keylink").to_string_lossy().into_owned();
        for path in ["secrets/key_material.txt", direct.as_str()] {
            let out = search(t.proj.clone(), path.to_string(), deny.clone()).await;
            assert!(!out.contains("FAKE_SECRET"), "{path}: {out}");
        }
        for path in ["keylink", via_link.as_str()] {
            let out = search(t.proj.clone(), path.to_string(), deny.clone()).await;
            assert!(
                !out.contains("FAKE_SECRET") && !out.contains("key_material.txt"),
                "{path}: {out}"
            );
        }
        // Controls: with no rule the same spellings do read it, and an allowed explicit file is searched under the rule.
        for path in ["secrets/key_material.txt", "keylink"] {
            let out = search(t.proj.clone(), path.to_string(), Vec::new()).await;
            assert!(
                out.contains("FAKE_SECRET")
                    || out.contains("key_material.txt")
                    || out.contains("keylink"),
                "{path}: {out}"
            );
        }
        let out = search(t.proj.clone(), "public.txt".to_string(), deny).await;
        assert!(
            out.contains("public.txt") || out.contains("FAKE_PUBLIC"),
            "{out}"
        );
    }

    /// P198 round 3: the post-filter contract, run through `search(cwd, path, deny globs) -> everything the tool printed`
    /// (file names appear in every output mode and in the glob listing; the files all contain `FAKE`).
    pub(crate) async fn check_round3<F, Fut>(search: F)
    where
        F: Fn(PathBuf, Option<String>, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        check_round3_with(search, true).await
    }

    /// [`check_round3`]; `gone_cwd_without_rules_runs` is false for a tool that must keep integration `0e5a6b09`'s
    /// invocation when there are no rules (codex `grep_files` sets `current_dir` unconditionally, so a missing cwd
    /// fails the spawn exactly as it did there).
    pub(crate) async fn check_round3_with<F, Fut>(search: F, gone_cwd_without_rules_runs: bool)
    where
        F: Fn(PathBuf, Option<String>, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        use super::ReadDenyFilter;
        let tmp = tempfile::TempDir::new().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let proj = base.join("proj");
        let files = [
            "proj/secrets/KEYA.txt",
            "proj/secrets/NOTESA.txt",
            "proj/secrets/x",
            "proj/Secrets/KEYB.txt",
            "proj/.ENV",
            "proj/src/SRCA.txt",
            "proj/sub/SUBPEM.pem",
            "proj/TOPPEM.pem",
            "proj/dir/DIRX.txt",
            "proj/dir/sub/DIRSUB.txt",
            "proj/BRACE.{pem,txt}",
            "proj/COLON:FILE.txt",
            "proj/!bang.txt",
            "proj/pubfile.txt",
            "outside/.ssh/SSHKEY.txt",
            "outside/OUTOK.txt",
        ];
        for rel in files {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, format!("FAKE {rel}\n")).unwrap();
        }
        let link = base.join("link");
        std::os::unix::fs::symlink(&proj, &link).unwrap();
        let gone = base.join("gone");
        let abs = |rel: &str| format!("{}/{}", proj.display(), rel);
        let s = |v: &str| v.to_string();

        struct Case {
            name: &'static str,
            cwd: PathBuf,
            path: Option<String>,
            deny: Vec<String>,
            hidden: Vec<&'static str>,
            shown: Vec<&'static str>,
        }
        let cases = vec![
            // (1) a symlinked session cwd.
            Case {
                name: "link cwd",
                cwd: link.clone(),
                path: None,
                deny: vec![s("secrets/**")],
                hidden: vec!["KEYA"],
                shown: vec!["pubfile"],
            },
            Case {
                name: "link cwd, dot",
                cwd: link.clone(),
                path: Some(s(".")),
                deny: vec![s("secrets/**")],
                hidden: vec!["KEYA"],
                shown: vec!["pubfile"],
            },
            Case {
                name: "link cwd, link rule",
                cwd: link.clone(),
                path: None,
                deny: vec![format!("{}/secrets/**", link.display())],
                hidden: vec!["KEYA"],
                shown: vec!["pubfile"],
            },
            // (2) case: the policy matcher is case-insensitive.
            Case {
                name: "case file",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("**/.env")],
                hidden: vec![".ENV"],
                shown: vec!["pubfile"],
            },
            Case {
                name: "case dir",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("secrets/**")],
                hidden: vec!["KEYA", "KEYB"],
                shown: vec!["pubfile", "SRCA"],
            },
            // (3) an absolute rule outside the cwd, reached through an ancestor search root.
            Case {
                name: "outside rule",
                cwd: proj.clone(),
                path: Some(base.display().to_string()),
                deny: vec![format!("{}/outside/.ssh/**", base.display())],
                hidden: vec!["SSHKEY"],
                shown: vec!["OUTOK", "pubfile"],
            },
            // (4) braces are literal for the policy.
            Case {
                name: "braces",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("*.{pem,txt}")],
                hidden: vec!["BRACE"],
                shown: vec!["SUBPEM", "TOPPEM", "pubfile"],
            },
            // (5) false-denial guards.
            Case {
                name: "abs star pem",
                cwd: proj.clone(),
                path: None,
                deny: vec![abs("*.pem")],
                hidden: vec!["TOPPEM"],
                shown: vec!["SUBPEM"],
            },
            Case {
                name: "trailing slash",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("src/")],
                hidden: vec![],
                shown: vec!["SRCA"],
            },
            Case {
                name: "literal child",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("secrets/x")],
                hidden: vec![],
                shown: vec!["KEYA", "NOTESA"],
            },
            Case {
                name: "dir star",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("dir/*")],
                hidden: vec!["DIRX"],
                shown: vec!["DIRSUB"],
            },
            Case {
                name: "bang rule",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("!bang.txt")],
                hidden: vec!["bang"],
                shown: vec!["pubfile", "SRCA", "KEYA"],
            },
            // (5c) an explicit directory is searched unless EVERYTHING below it is denied.
            Case {
                name: "dir literal child",
                cwd: proj.clone(),
                path: Some(s("secrets")),
                deny: vec![s("secrets/x")],
                hidden: vec![],
                shown: vec!["KEYA", "NOTESA"],
            },
            Case {
                name: "dir star child",
                cwd: proj.clone(),
                path: Some(s("dir")),
                deny: vec![s("dir/*")],
                hidden: vec!["DIRX"],
                shown: vec!["DIRSUB"],
            },
            Case {
                name: "dir all denied",
                cwd: proj.clone(),
                path: Some(s("secrets")),
                deny: vec![s("secrets/**")],
                hidden: vec!["KEYA", "NOTESA"],
                shown: vec![],
            },
            // (6) a name holding `:`.
            Case {
                name: "colon",
                cwd: proj.clone(),
                path: None,
                deny: vec![s("COLON:FILE.txt")],
                hidden: vec!["COLON"],
                shown: vec!["pubfile"],
            },
            // (7) a missing session cwd does not fail the spawn.
            Case {
                name: "gone cwd",
                cwd: gone.clone(),
                path: Some(proj.display().to_string()),
                deny: vec![abs("secrets/**")],
                hidden: vec!["KEYA"],
                shown: vec!["pubfile"],
            },
            Case {
                name: "gone cwd, no rule",
                cwd: gone.clone(),
                path: Some(proj.display().to_string()),
                deny: vec![],
                hidden: vec![],
                shown: vec!["pubfile", "KEYA"],
            },
        ];
        for c in cases {
            if c.name == "gone cwd, no rule" && !gone_cwd_without_rules_runs {
                continue;
            }
            // The policy's own verdicts, so a "shown" token is a file the policy allows.
            if let Some(f) = ReadDenyFilter::new(&c.cwd, &c.deny) {
                for (tok, rel) in [
                    ("SRCA", "src/SRCA.txt"),
                    ("NOTESA", "secrets/NOTESA.txt"),
                    ("DIRSUB", "dir/sub/DIRSUB.txt"),
                    ("SUBPEM", "sub/SUBPEM.pem"),
                ] {
                    if c.shown.contains(&tok) {
                        assert!(
                            !f.denies(&proj.join(rel), false),
                            "{}: the policy must allow {rel}",
                            c.name
                        );
                    }
                }
            }
            let out = search(c.cwd.clone(), c.path.clone(), c.deny.clone()).await;
            for h in &c.hidden {
                assert!(!out.contains(h), "{}: `{h}` must be hidden: {out}", c.name);
            }
            for v in &c.shown {
                assert!(
                    out.contains(v),
                    "{}: `{v}` must still be found: {out}",
                    c.name
                );
            }
            // The denied files' content never appears.
            for h in &c.hidden {
                assert!(
                    !out.contains(&format!("FAKE {h}")),
                    "{}: content of `{h}`: {out}",
                    c.name
                );
            }
        }
    }

    /// P198 round 4 tree under `proj`: allowed files (plain, two binary shapes, odd names) and, with `denied`, a
    /// `secrets` directory holding the same shapes with `FAKE_DENIED*` bodies.
    pub(crate) fn write_r4_tree(proj: &std::path::Path, denied: bool) {
        use std::os::unix::ffi::OsStrExt;
        let filler = "x".repeat(79).repeat(2600);
        let filler = filler
            .as_bytes()
            .chunks(79)
            .map(|c| format!("{}\n", std::str::from_utf8(c).unwrap()))
            .collect::<String>();
        let put = |rel: &[u8], body: Vec<u8>| {
            let p = proj.join(std::ffi::OsStr::from_bytes(rel));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        let early_then_nul =
            |tag: &str| format!("FAKE_{tag}\n{filler}\0 FAKE_{tag}_LATE\n").into_bytes();
        let nul_in_match = |tag: &str| format!("{filler}x\0 FAKE_{tag}\n").into_bytes();
        put(b"pub.txt", b"FAKE_PUB\n".to_vec());
        put(b"aa_bin", early_then_nul("BIN_EARLY"));
        put(b"zz_bin", nul_in_match("BIN_NOTICE"));
        put(b"odd:name.txt", b"FAKE_ODD\n".to_vec());
        put(b"nl\nname.txt", b"FAKE_NL\n".to_vec());
        put(b"bad\xff.txt", b"FAKE_BAD\n".to_vec());
        for i in 0..12 {
            put(format!("bins/b{i:02}").as_bytes(), nul_in_match("BIN_MANY"));
            put(
                format!("bins/c{i:02}").as_bytes(),
                early_then_nul("BIN_MANY2"),
            );
        }
        if denied {
            for i in 0..12 {
                put(
                    format!("secrets/t{i:02}.txt").as_bytes(),
                    format!("FAKE_DENIED_T{i}\n").into_bytes(),
                );
            }
            put(b"secrets/key.txt", b"FAKE_DENIED\n".to_vec());
            put(b"secrets/aa_bin.dat", early_then_nul("DENIED_BIN"));
            put(b"secrets/zz_bin.dat", nul_in_match("DENIED_NOTICE"));
            put(b"secrets/we\nird:name.txt", b"FAKE_DENIED_NL\n".to_vec());
            put(b"secrets/bad\xff.txt", b"FAKE_DENIED_BAD\n".to_vec());
        }
    }

    /// P198 round 4 contract, run through `search(cwd, path, deny globs) -> everything the tool printed` for the
    /// pattern `FAKE`: binary files (both notice shapes) before and after a denied file, odd file names, a failing
    /// ripgrep, and "a rule is present but nothing is denied" printing what no rule prints.
    pub(crate) async fn check_round4<F, Fut>(search: F)
    where
        F: Fn(PathBuf, Option<String>, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        use std::os::unix::fs::PermissionsExt;
        let t = tree();
        let proj = t.base.join("r4");
        std::fs::create_dir_all(&proj).unwrap();
        write_r4_tree(&proj, true);
        let deny = vec!["secrets/**".to_string()];
        // (1) a denied file's lines and name never appear, whatever binary notices sit beside it.
        for _ in 0..5 {
            let out = search(proj.clone(), None, deny.clone()).await;
            for bad in [
                "FAKE_DENIED",
                "key.txt",
                "aa_bin.dat",
                "zz_bin.dat",
                "ird:name",
                "secrets",
                "t00.txt",
            ] {
                assert!(!out.contains(bad), "`{bad}` leaked: {}", out.escape_debug());
            }
            assert!(
                out.contains("pub.txt") || out.contains("FAKE_PUB"),
                "an allowed file is still found: {}",
                out.escape_debug()
            );
        }
        // Control: without the rule the same tree does show them, so the checks above are not vacuous.
        let out = search(proj.clone(), None, Vec::new()).await;
        assert!(
            out.contains("key.txt") || out.contains("FAKE_DENIED"),
            "control: {}",
            out.escape_debug()
        );
        // (2) a mode-000 file and directory under the denied directory make ripgrep exit 2: nothing of them is shown.
        let locked = proj.join("secrets/locked.txt");
        std::fs::write(&locked, "FAKE_LOCKED\n").unwrap();
        std::fs::create_dir_all(proj.join("secrets/lockeddir")).unwrap();
        std::fs::write(proj.join("secrets/lockeddir/in.txt"), "FAKE_LOCKED_IN\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(
            proj.join("secrets/lockeddir"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let out = search(proj.clone(), None, deny.clone()).await;
        std::fs::set_permissions(
            proj.join("secrets/lockeddir"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        for bad in ["locked", "Permission denied", "secrets"] {
            assert!(!out.contains(bad), "`{bad}` leaked: {}", out.escape_debug());
        }
        // (5) a rule that denies nothing prints exactly what no rule prints (modulo ripgrep's parallel order).
        let plain = tree();
        let p5 = plain.base.join("r5");
        std::fs::create_dir_all(&p5).unwrap();
        write_r4_tree(&p5, false);
        std::fs::write(p5.join("g.txt"), "1\nFAKE\n3\n4\n5\n6\nFAKE\n8\n").unwrap();
        let none = search(p5.clone(), None, Vec::new()).await;
        let with_rule = search(p5.clone(), None, vec!["nothing-here/**".to_string()]).await;
        assert!(
            none.contains("FAKE_PUB") || none.contains("pub.txt"),
            "{}",
            none.escape_debug()
        );
        assert_eq!(
            sorted_lines(&none),
            sorted_lines(&with_rule),
            "a rule that denies nothing changes the output"
        );
    }

    /// P198 round 4: `**/*[0-9]` and `**/[!.]*` are not "total" under any directory, so a directory is entered and each
    /// child is judged by the matcher: `src/README.md` and `src/.env` are shown exactly when the policy allows a Read.
    /// `search(cwd, path, deny)` prints everything a tool printed for `FAKE`.
    pub(crate) async fn check_round4_rules<F, Fut>(search: F)
    where
        F: Fn(PathBuf, Option<String>, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        use super::ReadDenyFilter;
        let t = tree();
        let proj = t.base.join("r4rules");
        for (rel, body) in [
            ("src/README.md", "FAKE_README\n"),
            ("src/.env", "FAKE_DOTENV\n"),
            ("src/main1", "FAKE_MAIN1\n"),
        ] {
            let p = proj.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        for rule in ["**/*[0-9]", "**/[!.]*"] {
            let deny = vec![rule.to_string()];
            let f = ReadDenyFilter::new(&proj, &deny).unwrap();
            assert!(
                !f.denies(&proj.join("src"), true),
                "{rule}: `src` is not pruned"
            );
            let out = search(proj.clone(), None, deny).await;
            for (tok, rel) in [
                ("FAKE_README", "src/README.md"),
                ("FAKE_MAIN1", "src/main1"),
            ] {
                let allowed = !f.denies(&proj.join(rel), false);
                let shown = out.contains(tok) || out.contains(rel.rsplit('/').next().unwrap());
                assert_eq!(
                    shown,
                    allowed,
                    "{rule}: {rel} (policy allows: {allowed}): {}",
                    out.escape_debug()
                );
            }
            let dot_allowed = !f.denies(&proj.join("src/.env"), false);
            assert!(
                dot_allowed || !out.contains("FAKE_DOTENV"),
                "{rule}: denied .env leaked"
            );
        }
        // P175f: an absolute rule spelled through the symlink `base/link -> proj` also hides the physical spelling.
        let via_link = format!("{}/link/secrets/**", t.base.display());
        let control = search(
            t.proj.clone(),
            Some(t.proj.display().to_string()),
            Vec::new(),
        )
        .await;
        assert!(
            control.contains("FAKE_SECRET") || control.contains("key_material"),
            "control: {}",
            control.escape_debug()
        );
        for (cwd, path) in [
            (t.proj.clone(), Some(t.proj.display().to_string())),
            (t.proj.clone(), None),
            (t.base.clone(), Some(t.proj.display().to_string())),
        ] {
            let out = search(cwd, path.clone(), vec![via_link.clone()]).await;
            assert!(
                !out.contains("FAKE_SECRET") && !out.contains("key_material"),
                "via link, root {path:?}: {}",
                out.escape_debug()
            );
            assert!(
                out.contains("FAKE_PUBLIC") || out.contains("public.txt"),
                "via link, root {path:?}: sibling kept: {}",
                out.escape_debug()
            );
        }
    }

    /// P198 round 4 for the `list_dir` walkers, through `list(cwd, directory, deny globs) -> printed listing`: the rules
    /// `secrets/**`, `secrets/**/*` and `<abs cwd>/secrets/**` still hide the directory name, and `**/*[0-9]` /
    /// `**/[!.]*` list `src/README.md` and `src/.env` exactly when the policy allows a Read of them.
    pub(crate) async fn check_list_round4<F, Fut>(list: F)
    where
        F: Fn(PathBuf, String, Vec<String>) -> Fut,
        Fut: Future<Output = String>,
    {
        use super::ReadDenyFilter;
        let t = tree();
        let proj = t.base.join("r4list");
        for rel in ["secrets/key.txt", "src/README.md", "src/.env", "src/main1"] {
            let p = proj.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        for rule in [
            "secrets/**".to_string(),
            "secrets/**/*".to_string(),
            format!("{}/secrets/**", proj.display()),
        ] {
            let out = list(proj.clone(), ".".to_string(), vec![rule.clone()]).await;
            assert!(
                !has_name(&out, "secrets") && !out.contains("key.txt"),
                "{rule}: {out}"
            );
            assert!(has_name(&out, "src"), "{rule}: {out}");
        }
        for rule in ["**/*[0-9]", "**/[!.]*"] {
            let deny = vec![rule.to_string()];
            let f = ReadDenyFilter::new(&proj, &deny).unwrap();
            let out = list(proj.clone(), "src".to_string(), deny).await;
            for name in ["README.md", "main1"] {
                let allowed = !f.denies(&proj.join("src").join(name), false);
                assert_eq!(
                    has_name(&out, name),
                    allowed,
                    "{rule}: {name} (policy allows: {allowed}): {out}"
                );
            }
            let out = list(proj.clone(), ".".to_string(), vec![rule.to_string()]).await;
            assert!(
                has_name(&out, "src"),
                "{rule}: a directory is entered, not pruned: {out}"
            );
        }
        // P175f: an absolute rule spelled through the symlink `base/link -> proj` also hides the physical spelling.
        let out = list(
            t.proj.clone(),
            ".".to_string(),
            vec![format!("{}/link/secrets/**", t.base.display())],
        )
        .await;
        assert!(
            !out.contains("key_material.txt") && !has_name(&out, "secrets"),
            "via link: {out}"
        );
        assert!(
            has_name(&out, "public.txt") && has_name(&out, "secrets-public"),
            "via link: siblings kept: {out}"
        );
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures in a test-owned temp dir"
)]
#[cfg(all(test, target_os = "macos"))]
mod macos_name_tests {
    use super::*;
    use crate::util::path_match::macos_spellings;

    #[test]
    fn a_rule_covers_every_spelling_of_a_listed_or_searched_folder() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let (cwd, secret) = (root.join("ws"), root.join("Secret"));
        for dir in [&cwd, &secret, &secret.join("sub"), &root.join("open")] {
            std::fs::create_dir(dir).unwrap();
        }
        for file in ["Secret/key.env", "Secret/sub/key.env", "open/key.env"] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let whole = vec![format!("{}/**", secret.display())];
        let by_name = vec![format!("{}/**/*.env", secret.display())];
        for rules in [&whole, &by_name] {
            for dir in macos_spellings(&secret) {
                let list = ReadDenyFilter::new(&cwd, rules).unwrap().rooted(&dir);
                let mut search = ResultFilter::new(&cwd, &dir, rules);
                for file in ["key.env", "sub/key.env"] {
                    assert!(
                        list.denies(&dir.join(file), false),
                        "{rules:?} {dir:?} {file}"
                    );
                    assert!(search.denies(&dir.join(file)), "{rules:?} {dir:?} {file}");
                }
                assert_eq!(
                    list.denies(&dir.join("sub"), true),
                    rules == &whole,
                    "{dir:?}"
                );
            }
            // The file itself, its own inode included.
            for file in macos_spellings(&secret.join("key.env")) {
                let list = ReadDenyFilter::new(&cwd, rules).unwrap();
                assert!(list.denies(&file, false), "{rules:?} {file:?}");
            }
            // A walk that starts above the folder, and a folder no rule names.
            for dir in macos_spellings(&root) {
                let list = ReadDenyFilter::new(&cwd, rules).unwrap().rooted(&dir);
                let mut search = ResultFilter::new(&cwd, &dir, rules);
                assert!(list.denies(&dir.join("Secret/key.env"), false), "{dir:?}");
                assert!(search.denies(&dir.join("Secret/key.env")), "{dir:?}");
                assert!(!list.denies(&dir.join("open/key.env"), false), "{dir:?}");
                // A search root `realpath` cannot resolve stays refused as a whole, as before.
                let resolves = dunce::canonicalize(&dir).is_ok();
                assert_eq!(
                    search.denies(&dir.join("open/key.env")),
                    !resolves,
                    "{dir:?}"
                );
            }
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "test code: fixtures in a test-owned temp dir; a skipped volume is reported"
)]
#[cfg(all(test, target_os = "macos"))]
mod macos_rule_side_tests {
    use super::*;

    /// A rule written through a link, or a cwd, spelled through the data volume: its old physical alias and the system
    /// name both bind, for a list and a search.
    #[test]
    fn a_rule_keeps_its_old_alias_and_gains_the_system_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let data = |p: &Path| PathBuf::from(format!("/System/Volumes/Data{}", p.display()));
        if !data(&root).exists() {
            println!("skipped, this volume does not accept it: {:?}", data(&root));
            return;
        }
        let (secret, other) = (root.join("Secret"), root.join("Other"));
        for dir in [&secret, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("key"), "x").unwrap();
        }
        std::os::unix::fs::symlink(data(&secret), root.join("rulelink")).unwrap();
        std::os::unix::fs::symlink(&other, secret.join("escape")).unwrap();
        let by_link = vec![format!("{}/rulelink/**", root.display())];
        let relative = vec!["Secret/**".to_owned()];
        for (cwd, rules, paths) in [
            (
                &root,
                &by_link,
                [data(&secret).join("escape/key"), secret.join("key")],
            ),
            (
                &data(&root),
                &relative,
                [secret.join("key"), data(&secret).join("key")],
            ),
        ] {
            for path in paths {
                let list = ReadDenyFilter::new(cwd, rules).unwrap();
                assert!(list.denies(&path, false), "{rules:?} {path:?}");
                let mut search = ResultFilter::new(cwd, &path, rules);
                assert!(search.denies(&path), "{rules:?} {path:?}");
            }
        }
    }
}
