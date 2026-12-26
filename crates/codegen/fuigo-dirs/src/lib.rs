//! Home-directory resolution generally: USERPROFILE-first `home_dir`, plus
//! fuigo-home (`$FUIGO_HOME` or `<home>/.fuigo`). Shared by `fuigo-config`
//! and `fuigo-fast-worktree`.
//!
//! Which function to call:
//! - [`fuigo_home`]: the usual choice, a memoised, created path to build on.
//! - [`user_fuigo_home`]: `None` instead of a cwd fallback when no home resolves.
//! - [`default_fuigo_home`]: the `<home>/.fuigo` default, ignoring `$FUIGO_HOME`, so callers can detect an override.
//! - [`resolve_fuigo_home`]: a fresh, uncached resolve.
//! - [`resolve_fuigo_home_with_source`]: [`resolve_fuigo_home`] plus where the path came from.
//! - [`home_dir`]: the home directory itself, for sibling dot dirs (`~/.claude`, `~/.agents`, ...).
//!
//! [`contained`] reads repository- and plugin-scoped files only from inside their folder.
//!
//! TODO: collapse these getters by threading the path through config as an
//! explicit value.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub mod contained;

/// Where a resolved fuigo home came from, so "why did fuigo pick this
/// directory?" is answerable in diagnostics without re-reading the
/// environment at the asking site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuigoHomeSource {
    /// A non-empty `$FUIGO_HOME` override.
    EnvOverride,
    /// `<home>/.fuigo` derived from the home directory.
    HomeDefault,
}

/// The user's home directory via [`std::env::home_dir`]: `HOME` on Unix (with
/// a passwd fallback), `USERPROFILE` on Windows.
///
/// Deliberately not `dirs::home_dir()`: on Windows `dirs` asks the
/// known-folder API and ignores a redirected `USERPROFILE`, while this crate
/// resolves `~/.fuigo` from the profile variable — mixing the two sources puts
/// the fuigo directory and other home-anchored dot directories in different
/// trees. Every home-anchored path must come from this one function.
#[allow(deprecated, clippy::disallowed_methods)] // the one sanctioned std::env::home_dir call
pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

/// `<home>/.fuigo`, canonicalized via `dunce` (not `std::fs::canonicalize`,
/// which yields Windows `\\?\` verbatim paths).
fn fuigo_home_in(home: &Path) -> PathBuf {
    dunce::canonicalize(home)
        .unwrap_or_else(|_| home.to_path_buf())
        .join(".fuigo")
}

/// `$FUIGO_HOME` verbatim when non-empty, else `<home>/.fuigo`. The env value is
/// used as-is (not canonicalized) so it stays stable and comparable: callers do
/// literal prefix checks against it, and downstream symlink guards must still see
/// its original components.
fn resolve_fuigo_home_from(
    fuigo_home_env: Option<&OsStr>,
    os_home: Option<&Path>,
) -> Option<(PathBuf, FuigoHomeSource)> {
    if let Some(env) = fuigo_home_env.filter(|env| !env.is_empty()) {
        return Some((PathBuf::from(env), FuigoHomeSource::EnvOverride));
    }
    os_home.map(|home| (fuigo_home_in(home), FuigoHomeSource::HomeDefault))
}

/// Resolve the fuigo home from the environment (fresh, no cache); `None` if neither resolves.
pub fn resolve_fuigo_home() -> Option<PathBuf> {
    resolve_fuigo_home_with_source().map(|(home, _)| home)
}

/// [`resolve_fuigo_home`] plus the [`FuigoHomeSource`] the path came from.
pub fn resolve_fuigo_home_with_source() -> Option<(PathBuf, FuigoHomeSource)> {
    resolve_fuigo_home_from(
        std::env::var_os("FUIGO_HOME").as_deref(),
        home_dir().as_deref(),
    )
}

/// `$FUIGO_SUBSCRIPTIONS_PATH` as given when non-empty: a subscription store outside the fuigo home, for a launcher that
/// runs Fuigo with a private home but the user's own sign-ins. Its readers refuse a relative or linked folder; a trailing
/// separator, which would make the link check follow the link, is dropped.
pub fn subscriptions_dir_override() -> Option<PathBuf> {
    std::env::var_os("FUIGO_SUBSCRIPTIONS_PATH")
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(&dir).components().collect())
}

/// The subscription store of `fuigo_home`: [`subscriptions_dir_override`], else `<fuigo_home>/subscriptions`.
pub fn subscriptions_dir(fuigo_home: &Path) -> PathBuf {
    subscriptions_dir_override().unwrap_or_else(|| fuigo_home.join("subscriptions"))
}

/// The default `<home>/.fuigo`, used when `$FUIGO_HOME` is unset.
pub fn default_fuigo_home() -> PathBuf {
    fuigo_home_in(&home_dir().unwrap_or_else(|| PathBuf::from(".")))
}

/// What [`fuigo_home`] last resolved, and the inputs it resolved them from.
struct HomeMemo {
    fuigo_home_env: Option<std::ffi::OsString>,
    os_home: Option<PathBuf>,
    path: PathBuf,
}

/// Create the fuigo home if it is missing, and ONLY then: the home itself is made with mode 0700 (unix), parents as
/// `create_dir_all` makes them. `mkdir` applies `mode & !umask`, and a umask can only remove bits, so 0700 comes out
/// 0700 under every umask (including 002, the Ubuntu desktop default) and no chmod is needed. A home that already
/// exists is never touched: its mode stays whatever the user (or an older version) left. Windows: plain `create_dir_all`.
pub fn ensure_private_home(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let result = std::fs::create_dir(path);
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

/// The fuigo home, created if missing (see [`ensure_private_home`]); falls back to [`default_fuigo_home`]
/// when neither `$FUIGO_HOME` nor a home resolves.
///
/// Memoised on the INPUTS (`$FUIGO_HOME` and the OS home), not pinned for the
/// process. In a shipped binary those never change, so this is the same single
/// resolve-and-create it always was. In a test binary a guarded test that
/// redirects `$FUIGO_HOME` sees its own directory, and a test that finishes and
/// restores the variable sees the restored one. The previous `OnceLock` pinned
/// whatever the FIRST caller in the process saw, so an early guarded test froze a
/// temporary directory for the whole binary (later deleted underneath everyone)
/// and every later guard was ignored by anything routed through this function --
/// which is how a test came to write `~/.fuigo/config.toml`.
pub fn fuigo_home() -> PathBuf {
    static MEMO: Mutex<Option<HomeMemo>> = Mutex::new(None);
    let fuigo_home_env = std::env::var_os("FUIGO_HOME");
    let os_home = home_dir();
    let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = memo.as_ref()
        && m.fuigo_home_env == fuigo_home_env
        && m.os_home == os_home
    {
        return m.path.clone();
    }
    let path = resolve_fuigo_home_from(fuigo_home_env.as_deref(), os_home.as_deref())
        .map(|(home, _)| home)
        .unwrap_or_else(default_fuigo_home);
    if let Err(err) = ensure_private_home(&path) {
        tracing::warn!(path = %path.display(), %err, "failed to create fuigo home");
    }
    *memo = Some(HomeMemo {
        fuigo_home_env,
        os_home,
        path: path.clone(),
    });
    path
}

/// Like [`fuigo_home`], but `None` when no home resolves (no cwd fallback), and `None` when `$FUIGO_HOME` is relative.
///
/// u35 t1 (Astra d2 H1): every user-tier authority input (the user `config.toml` and its permission rules and launch
/// mode, `managed_config.toml`, the folder-trust store) is read through this. A relative `$FUIGO_HOME` (`.fuigo`)
/// would resolve against the current folder, so a cloned repository could supply the "user" config; it is ignored
/// with a warning instead, as if no home resolved.
pub fn user_fuigo_home() -> Option<PathBuf> {
    let (home, _) = resolve_fuigo_home_with_source()?;
    if !home.is_absolute() {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                home = %home.display(),
                "FUIGO_HOME is a relative path: Fuigo settings and folder trust are ignored; set it to an absolute directory"
            );
        });
        return None;
    }
    Some(fuigo_home())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::ffi::OsString;

    /// Serialises the tests that change the process umask.
    #[cfg(unix)]
    pub(crate) static UMASK_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    #[test]
    fn fresh_home_is_0700_under_umask_002_and_existing_home_is_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let _g = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: umask only; restored below, and serialised by UMASK_LOCK.
        let old = unsafe { libc::umask(0o002) };
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("a").join(".fuigo");
        let made = ensure_private_home(&home);
        let mode = std::fs::metadata(&home).map(|m| m.permissions().mode() & 0o7777);
        // An existing 775 home is left exactly as it is.
        let old_home = tmp.path().join("old");
        std::fs::create_dir(&old_home).unwrap();
        std::fs::set_permissions(&old_home, std::fs::Permissions::from_mode(0o775)).unwrap();
        let again = ensure_private_home(&old_home);
        let old_mode = std::fs::metadata(&old_home).map(|m| m.permissions().mode() & 0o7777);
        unsafe { libc::umask(old) };
        made.unwrap();
        again.unwrap();
        assert_eq!(mode.unwrap(), 0o700);
        assert_eq!(old_mode.unwrap(), 0o775);
    }

    #[test]
    fn env_wins_over_os_home() {
        let resolved =
            resolve_fuigo_home_from(Some(OsStr::new("/custom/home")), Some(Path::new("/home/u")));
        assert_eq!(
            resolved,
            Some((PathBuf::from("/custom/home"), FuigoHomeSource::EnvOverride))
        );
    }

    #[test]
    fn env_used_verbatim_even_when_it_exists() {
        // A real, existing dir whose canonical form differs (macOS symlinks
        // `/var` -> `/private/var`): the env value must come back unchanged.
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolve_fuigo_home_from(Some(tmp.path().as_os_str()), None);
        assert_eq!(
            resolved,
            Some((tmp.path().to_path_buf(), FuigoHomeSource::EnvOverride))
        );
    }

    #[test]
    fn empty_env_falls_through_to_os_home() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolve_fuigo_home_from(Some(&OsString::new()), Some(tmp.path()));
        assert_eq!(
            resolved,
            Some((
                dunce::canonicalize(tmp.path()).unwrap().join(".fuigo"),
                FuigoHomeSource::HomeDefault
            ))
        );
    }

    #[test]
    fn default_fuigo_home_has_no_verbatim_prefix() {
        // The reason we canonicalize via dunce: std::fs::canonicalize yields
        // `\\?\` verbatim paths on Windows that break git and byte-exact
        // comparisons. No-op assertion on Unix.
        let home = default_fuigo_home();
        assert!(!home.to_string_lossy().starts_with(r"\\?\"));
        assert!(home.ends_with(".fuigo"));
    }

    /// Serialises the tests below: they write the process environment.
    static ENV: Mutex<()> = Mutex::new(());

    /// Restores `$FUIGO_HOME` on drop, even when an assertion panics.
    struct Restore(Option<OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: every writer of the environment in this test binary holds `ENV`.
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("FUIGO_HOME", v),
                    None => std::env::remove_var("FUIGO_HOME"),
                }
            }
        }
    }

    /// A redirect must be visible (no pinning by an earlier call) and must be
    /// undone by restoring the variable (no escape into a stale directory).
    #[test]
    fn fuigo_home_follows_the_variable_instead_of_pinning_the_first_value() {
        let _lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = Restore(std::env::var_os("FUIGO_HOME"));
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        // SAFETY: `ENV` is held.
        unsafe { std::env::set_var("FUIGO_HOME", first.path()) };
        assert_eq!(fuigo_home(), first.path());
        assert_eq!(user_fuigo_home().as_deref(), Some(first.path()));

        // The first call above must not have pinned `first` for the process.
        // SAFETY: `ENV` is held.
        unsafe { std::env::set_var("FUIGO_HOME", second.path()) };
        assert_eq!(fuigo_home(), second.path());
        assert_eq!(user_fuigo_home().as_deref(), Some(second.path()));

        // And restoring the earlier value must not leave `second` behind.
        // SAFETY: `ENV` is held.
        unsafe { std::env::set_var("FUIGO_HOME", first.path()) };
        assert_eq!(fuigo_home(), first.path());
    }

    #[test]
    fn fuigo_home_creates_a_missing_override_directory() {
        let _lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = Restore(std::env::var_os("FUIGO_HOME"));
        let base = tempfile::tempdir().unwrap();
        let target = base.path().join("not").join("yet");
        // SAFETY: `ENV` is held.
        unsafe { std::env::set_var("FUIGO_HOME", &target) };
        assert_eq!(fuigo_home(), target);
        assert!(target.is_dir());
    }

    #[test]
    fn none_when_nothing_resolves() {
        assert_eq!(
            resolve_fuigo_home_from(/* fuigo_home_env */ None, /* os_home */ None),
            None
        );
    }
}
