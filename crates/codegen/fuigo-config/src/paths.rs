use std::path::PathBuf;

pub use fuigo_dirs::{default_fuigo_home, fuigo_home, user_fuigo_home};

#[cfg(target_os = "macos")]
const CLAUDE_MANAGED_SETTINGS_PATH: &str =
    "/Library/Application Support/ClaudeCode/managed-settings.json";
#[cfg(target_os = "linux")]
const CLAUDE_MANAGED_SETTINGS_PATH: &str = "/etc/claude-code/managed-settings.json";

/// Canonical fuigo application path: `$FUIGO_HOME/bin/fuigo` (Unix) or `fuigo.exe` (Windows).
pub fn fuigo_application() -> PathBuf {
    fuigo_application_in(&fuigo_home())
}

/// [`fuigo_application`] under an explicit home instead of `$FUIGO_HOME`.
pub fn fuigo_application_in(home: &std::path::Path) -> PathBuf {
    let name = if cfg!(windows) { "fuigo.exe" } else { "fuigo" };
    home.join("bin").join(name)
}

/// System-wide config directory: `/etc/fuigo/` on Unix, `None` on Windows.
pub fn system_config_dir() -> Option<PathBuf> {
    #[cfg(feature = "test-seams")]
    if let Some(dir) = admin_root_override::current() {
        return Some(dir);
    }
    if cfg!(unix) {
        Some(PathBuf::from("/etc/fuigo"))
    } else {
        None
    }
}

/// P183 round 10: a test-only replacement for `/etc/fuigo`, so tests of the remote-fetch, crash-handler and hints sites can
/// point the whole admin-policy reader at a temp directory. Guarded two ways: it exists only under the `test-seams` cargo
/// feature (enabled solely from other crates' `[dev-dependencies]`; resolver 2 keeps it out of every normal build, so a
/// release binary has neither this module nor a way to set it), and it is a function call (per thread), never an environment variable.
#[cfg(feature = "test-seams")]
pub mod admin_root_override {
    use std::cell::RefCell;
    use std::path::PathBuf;

    // Per thread: a test's code under test runs on the test's own thread, so parallel tests never see each other's override.
    thread_local! {
        static CURRENT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    pub(crate) fn current() -> Option<PathBuf> {
        CURRENT.with(|c| c.borrow().clone())
    }

    /// Holds the override on this thread until dropped.
    pub struct Guard(());

    pub fn set(dir: PathBuf) -> Guard {
        CURRENT.with(|c| *c.borrow_mut() = Some(dir));
        Guard(())
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT.with(|c| *c.borrow_mut() = None);
        }
    }
}

/// System path for the managed-settings.json used for settings compat, if it exists.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn claude_managed_settings_path() -> Option<PathBuf> {
    let path = PathBuf::from(CLAUDE_MANAGED_SETTINGS_PATH);
    path.exists().then_some(path)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn claude_managed_settings_path() -> Option<PathBuf> {
    None
}

/// The platform path where managed-settings.json would live for settings compat, whether or not it exists.
/// `None` on unsupported platforms.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn claude_managed_settings_probe_path() -> Option<PathBuf> {
    Some(PathBuf::from(CLAUDE_MANAGED_SETTINGS_PATH))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn claude_managed_settings_probe_path() -> Option<PathBuf> {
    None
}

/// Max bytes for a single directory name component (macOS APFS, Linux ext4, NTFS all enforce 255 bytes).
const MAX_DIRNAME_BYTES: usize = 255;

/// Encode a CWD string into a filesystem-safe directory name component.
///
/// Short CWDs (URL-encoded form <= 255 bytes) use URL-encoding for backward compatibility and human readability on disk.
/// Long CWDs (> 255 bytes encoded) use a compact `{slug}-{blake3_hex16}` form that is always <= 57 bytes.
/// Callers must write a `.cwd` metadata file via [`ensure_sessions_cwd_dir`] so the original CWD can be recovered by [`decode_cwd_from_dirname`].
pub fn encode_cwd_dirname(cwd: &str) -> String {
    let url_encoded = urlencoding::encode(cwd);
    if url_encoded.len() <= MAX_DIRNAME_BYTES {
        return url_encoded.into_owned();
    }
    let hash = blake3::hash(cwd.as_bytes());
    let hash16 = &hash.to_hex()[..16];
    let leaf = std::path::Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let slug = slugify(leaf, 40);
    let slug = if slug.is_empty() { "workspace" } else { &slug };
    format!("{slug}-{hash16}")
}

/// Whether a decoded session-bucket name is a whole cwd path: `/…` (Unix), `X:…` or a UNC `\\server\…` (Windows).
fn is_absolute_cwd_string(s: &str, windows: bool) -> bool {
    s.starts_with('/') || (windows && (s.chars().nth(1) == Some(':') || s.starts_with("\\\\")))
}

/// Recover the original CWD from a sessions CWD directory.
///
/// Tries URL-decoding the directory name first (works for short/legacy dirs).
/// Falls back to reading a `.cwd` metadata file inside the directory (written by [`ensure_sessions_cwd_dir`] for hash-based dirs).
pub fn decode_cwd_from_dirname(dir: &std::path::Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    if let Ok(decoded) = urlencoding::decode(name) {
        let s = decoded.into_owned();
        // URL-decoded absolute CWDs always start with `/` (Unix) or a drive letter (Windows)
        // The slug-hash form never does, so this distinguishes the two encodings unambiguously
        if is_absolute_cwd_string(&s, cfg!(windows)) {
            return Some(s);
        }
    }
    std::fs::read_to_string(dir.join(".cwd"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Best-effort chmod 0700 on Unix, no-op elsewhere: session dirs hold chat history, and creators re-run on every touch so the mode self-heals.
/// Failures are logged (not returned): on chmod-hostile filesystems (FAT, some network mounts) healing pre-existing loose dirs can never succeed.
/// That must be visible.
pub fn set_dir_owner_only(dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
            tracing::debug!(?e, dir = %dir.display(), "failed to chmod session dir owner-only");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// `create_dir_all` with directories born 0700 on Unix (no umask window), plus a self-heal chmod for a pre-existing `dir`.
/// Prefer this over bare `create_dir_all` for anything under `sessions/`.
pub fn create_dir_all_owner_only(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    set_dir_owner_only(dir);
    Ok(())
}

/// Make `options` create its file 0600 on Unix (P150, S14): a session file holds what the model saw, and a mode set at
/// creation leaves no window (a umask can only remove bits). A no-op elsewhere (Windows ACLs are applied by the
/// session store itself).
pub fn owner_only_file_options(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

/// Tighten an open file to 0600 when it has any other mode (Unix; one an older version created looser). Best effort:
/// a filesystem without modes must not stop the write, so a failure is logged at debug and ignored.
pub fn tighten_file_owner_only(file: &std::fs::File, path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file
            .metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o777 != 0o600)
            && let Err(e) = file.set_permissions(std::fs::Permissions::from_mode(0o600))
        {
            tracing::debug!(?e, path = %path.display(), "failed to chmod session file owner-only");
        }
    }
    #[cfg(not(unix))]
    let _ = (file, path);
}

/// [`tighten_file_owner_only`] for a lock/state file that the caller OPENED BY PATH (which follows symlinks): tighten only
/// when the open handle is a regular file owned by this user AND `path` still names that same inode (not a symlink), so a
/// symlinked or foreign file's mode is never changed. fstat + fchmod on the descriptor, never chmod by path.
pub fn tighten_own_regular_file_owner_only(file: &std::fs::File, path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(open_meta), Ok(path_meta)) = (file.metadata(), std::fs::symlink_metadata(path))
        else {
            return;
        };
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if open_meta.is_file()
            && path_meta.is_file()
            && open_meta.uid() == euid
            && open_meta.dev() == path_meta.dev()
            && open_meta.ino() == path_meta.ino()
        {
            tighten_file_owner_only(file, path);
        }
    }
    #[cfg(not(unix))]
    let _ = (file, path);
}

/// Create (truncate) `path` owner-only (0600 on Unix, tightened if it existed looser) and return it for writing.
pub fn create_file_owner_only(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let file = owner_only_file_options(
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
    )
    .open(path)?;
    tighten_file_owner_only(&file, path);
    Ok(file)
}

/// `std::fs::write`, owner-only (see [`create_file_owner_only`]).
pub fn write_file_owner_only(
    path: &std::path::Path,
    bytes: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    create_file_owner_only(path)?.write_all(bytes.as_ref())
}

/// Build the CWD-level session directory path: `fuigo_home()/sessions/{encode_cwd_dirname(cwd)}`.
/// Does **not** create the directory on disk; use [`ensure_sessions_cwd_dir`] when the directory must exist.
#[allow(
    clippy::disallowed_methods,
    reason = "the producer definitions: resolve the cwd bucket <fuigo_home>/sessions/<cwd>/ and create only the sessions root and that bucket, never a session folder"
)]
pub fn sessions_cwd_dir(cwd: &str) -> PathBuf {
    sessions_cwd_dir_in(&fuigo_home(), cwd)
}

/// [`sessions_cwd_dir`] with an injectable fuigo home, the single source of truth for the `sessions/<encoded-cwd>` path shape.
pub fn sessions_cwd_dir_in(fuigo_home: &std::path::Path, cwd: &str) -> PathBuf {
    sessions_root_in(fuigo_home).join(encode_cwd_dirname(cwd))
}

/// `<fuigo_home>/sessions`, the at-rest roots R1 and R2 (1.0.47 S2): the single producer. Every file under it is written
/// through `fuigo_secrets::at_rest`; `scripts/ci/at-rest-roots.py` rejects a hand-built join and lists every call.
pub fn sessions_root() -> PathBuf {
    sessions_root_in(&fuigo_home())
}

/// [`sessions_root`] with an injectable fuigo home.
pub fn sessions_root_in(fuigo_home: &std::path::Path) -> PathBuf {
    fuigo_home.join("sessions")
}

/// `<fuigo_home>/logs`, the at-rest root R3 (1.0.47 S2): the single producer (see [`sessions_root`]).
pub fn logs_dir() -> PathBuf {
    logs_dir_in(&fuigo_home())
}

/// [`logs_dir`] with an injectable fuigo home.
pub fn logs_dir_in(fuigo_home: &std::path::Path) -> PathBuf {
    fuigo_home.join("logs")
}

/// Create the CWD-level session directory and write a `.cwd` metadata file when hash-based encoding is used (long paths).
/// For short paths the `.cwd` file is not written because the directory name itself is reversible via URL-decoding.
#[allow(
    clippy::disallowed_methods,
    reason = "the producer definitions: resolve the cwd bucket <fuigo_home>/sessions/<cwd>/ and create only the sessions root and that bucket, never a session folder"
)]
pub fn ensure_sessions_cwd_dir(cwd: &str) -> std::io::Result<PathBuf> {
    ensure_sessions_cwd_dir_in(&fuigo_home(), cwd)
}

static SESSION_PERSISTENCE_OFF: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// F12 (`--no-session-persistence`): from now until the process exits nothing under `<fuigo_home>/sessions` is created,
/// written or removed. The switch lives here, the lowest crate every writer of that tree depends on (the session
/// writer, the permission store, the sandbox's event log and session-directory check); `fuigo_session_writer`
/// re-exports it. One-way: a headless run sets it before its agent starts.
pub fn disable_session_persistence() {
    SESSION_PERSISTENCE_OFF.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether [`disable_session_persistence`] was called in this process.
pub fn session_persistence_disabled() -> bool {
    SESSION_PERSISTENCE_OFF.load(std::sync::atomic::Ordering::SeqCst)
}

/// [`ensure_sessions_cwd_dir`] with an injectable fuigo home. With session persistence off (F12) nothing is created and
/// the call fails with `PermissionDenied`.
#[allow(
    clippy::disallowed_methods,
    reason = "the producer definitions: resolve the cwd bucket <fuigo_home>/sessions/<cwd>/ and create only the sessions root and that bucket, never a session folder"
)]
pub fn ensure_sessions_cwd_dir_in(
    fuigo_home: &std::path::Path,
    cwd: &str,
) -> std::io::Result<PathBuf> {
    if session_persistence_disabled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "session persistence is off (--no-session-persistence): the sessions folder is not created",
        ));
    }
    let encoded_name = encode_cwd_dirname(cwd);
    let dir = sessions_cwd_dir_in(fuigo_home, cwd);
    // The 0700 dir and root shield everything beneath (children with looser modes, cwd-path dirnames, the session search index)
    create_dir_all_owner_only(&dir)?;
    set_dir_owner_only(&sessions_root_in(fuigo_home));
    // Hash-based encoding is in use when the dirname differs from the plain URL-encoded form
    // Write a `.cwd` file so decode can recover the original path
    // O_CREAT|O_EXCL via create_new avoids TOCTOU races with parallel session starts
    if encoded_name != urlencoding::encode(cwd).as_ref() {
        let cwd_file = dir.join(".cwd");
        match owner_only_file_options(std::fs::OpenOptions::new().write(true).create_new(true))
            .open(&cwd_file)
        {
            Ok(mut f) => {
                std::io::Write::write_all(&mut f, cwd.as_bytes())?;
                // Fsync the write-capable create_new handle before drop.
                // A later parent-dir sync would otherwise freeze a present but empty/torn marker that path recovery cannot fall back from
                // AlreadyExists skips rewrite (O_EXCL)
                f.sync_all()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(dir)
}

fn slugify(input: &str, max_len: usize) -> String {
    let mut result = String::with_capacity(input.len());
    let mut prev_dash = false;
    for c in input.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            result.push(c);
            prev_dash = false;
        } else if !prev_dash {
            result.push('-');
            prev_dash = true;
        }
    }
    let trimmed = result.trim_matches('-');
    trimmed.chars().take(max_len).collect()
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    #[test]
    fn unc_cwd_dirnames_decode_on_windows() {
        assert!(super::is_absolute_cwd_string(
            "\\\\server\\share\\proj",
            true
        ));
        assert!(super::is_absolute_cwd_string("C:\\proj", true));
        assert!(!super::is_absolute_cwd_string("\\\\server\\share", false));
        assert!(super::is_absolute_cwd_string("/home/u/proj", false));
        assert!(!super::is_absolute_cwd_string(
            "slug-0123456789abcdef",
            true
        ));
    }

    use super::*;
    use tempfile::TempDir;

    /// Realistic CWDs whose URL-encoded form exceeds 255 bytes, forcing the hash fallback.
    const LONG_CWDS: &[&str] = &[
        "/Users/dev/Documents/開発プロジェクト/機能追加/テスト環境/ソースコード/main-branch",
        "/Users/user/Library/Mobile Documents/com~apple~CloudDocs/项目文件/深层嵌套目录/更深层次的/工作区域/project",
        "/Users/user/Library/CloudStorage/OneDrive-대한민국회사/프로젝트/개발환경/소스코드/백엔드/서비스/my-app",
        "/Users/user/Documents/工作文件夹/二零二六年项目/子目录一/子目录二/子目录三/源代码/code",
    ];

    #[test]
    fn long_cwd_uses_hash_fallback_within_name_max() {
        let long_cwd = format!("/Users/test/{}", "中".repeat(30));
        let encoded = encode_cwd_dirname(&long_cwd);
        assert!(encoded.len() <= MAX_DIRNAME_BYTES);
        assert!(!encoded.starts_with("%2F"));
    }

    #[test]
    fn different_long_paths_produce_different_hashes() {
        let a = format!("/Users/test/{}", "中".repeat(30));
        let b = format!("/Users/test/{}", "日".repeat(30));
        assert_ne!(encode_cwd_dirname(&a), encode_cwd_dirname(&b));
    }

    #[test]
    fn decode_reads_cwd_file_for_hash_dirs() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("some-slug-abcdef0123456789");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".cwd"), "/original/long/path").unwrap();
        assert_eq!(
            decode_cwd_from_dirname(&dir),
            Some("/original/long/path".to_string())
        );
    }

    #[test]
    fn decode_returns_none_without_cwd_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("some-slug-abcdef0123456789");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(decode_cwd_from_dirname(&dir), None);
    }

    #[test]
    fn full_roundtrip_on_real_filesystem_for_long_cwds() {
        let tmp = TempDir::new().unwrap();
        for cwd in LONG_CWDS {
            let encoded = encode_cwd_dirname(cwd);
            let dir = tmp.path().join(&encoded);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(".cwd"), cwd).unwrap();
            assert_eq!(decode_cwd_from_dirname(&dir).as_deref(), Some(*cwd));
        }
    }

    #[test]
    fn short_cwds_use_url_encoding_and_roundtrip_on_real_filesystem() {
        let tmp = TempDir::new().unwrap();
        for cwd in [
            "/Users/foo/project",
            "/tmp",
            "/Users/user/Documents/project-名前",
        ] {
            let encoded = encode_cwd_dirname(cwd);
            assert_eq!(encoded, urlencoding::encode(cwd).into_owned());
            let dir = tmp.path().join(&encoded);
            std::fs::create_dir_all(&dir).unwrap();
            assert_eq!(decode_cwd_from_dirname(&dir).as_deref(), Some(cwd));
        }
    }

    #[cfg(unix)]
    fn unix_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    #[cfg(unix)]
    fn set_dir_owner_only_restricts_mode_to_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("child");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        set_dir_owner_only(&dir);

        assert_eq!(unix_mode(&dir), 0o700);
    }

    #[test]
    #[cfg(unix)]
    fn create_dir_all_owner_only_creates_chain_born_0700() {
        let tmp = TempDir::new().unwrap();
        let leaf = tmp.path().join("a").join("b");
        create_dir_all_owner_only(&leaf).unwrap();
        assert_eq!(unix_mode(&leaf), 0o700, "leaf must be 0700");
        assert_eq!(
            unix_mode(leaf.parent().unwrap()),
            0o700,
            "created intermediate must be born 0700"
        );
    }

    #[test]
    #[cfg(unix)]
    fn create_dir_all_owner_only_retightens_existing_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("existing");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        create_dir_all_owner_only(&dir).unwrap();

        assert_eq!(unix_mode(&dir), 0o700);
    }

    #[test]
    #[cfg(unix)]
    fn ensure_sessions_cwd_dir_creates_owner_only_dir_and_root() {
        let home = TempDir::new().unwrap();
        let dir = ensure_sessions_cwd_dir_in(home.path(), "/some/project").unwrap();
        assert!(dir.is_dir());
        assert_eq!(unix_mode(&dir), 0o700);
        assert_eq!(
            unix_mode(&home.path().join("sessions")),
            0o700,
            "sessions root must be 0700 (shields stale children and the search index)"
        );
    }

    #[test]
    #[cfg(unix)]
    fn ensure_sessions_cwd_dir_retightens_existing_loose_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let home = TempDir::new().unwrap();
        let root = home.path().join("sessions");
        let dir = ensure_sessions_cwd_dir_in(home.path(), "/some/project").unwrap();
        // Simulate dirs created by an older fuigo with umask-default perms.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let again = ensure_sessions_cwd_dir_in(home.path(), "/some/project").unwrap();

        assert_eq!(again, dir);
        assert_eq!(unix_mode(&dir), 0o700, "mode must self-heal on next touch");
        assert_eq!(unix_mode(&root), 0o700, "root must self-heal on next touch");
    }

    #[test]
    #[cfg(unix)]
    fn ensure_sessions_cwd_dir_hash_encoded_writes_cwd_file_and_owner_only() {
        let home = TempDir::new().unwrap();
        let long_cwd = format!("/Users/test/{}", "中".repeat(30));
        let dir = ensure_sessions_cwd_dir_in(home.path(), &long_cwd).unwrap();
        assert_eq!(unix_mode(&dir), 0o700);
        assert_eq!(std::fs::read_to_string(dir.join(".cwd")).unwrap(), long_cwd);
        assert_eq!(
            unix_mode(&dir.join(".cwd")),
            0o600,
            "P150: the .cwd marker is owner-only"
        );
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Hello World!", 40), "hello-world");
    }

    #[test]
    fn slugify_cjk_produces_empty() {
        assert_eq!(slugify("深层目录", 40), "");
    }

    #[test]
    fn slugify_truncates() {
        assert_eq!(slugify(&"a".repeat(100), 10).len(), 10);
    }
}

/// P150 (S14): the owner-only file helpers create 0600 and tighten a looser existing file.
#[cfg(all(test, unix))]
#[test]
fn p150_write_file_owner_only_creates_and_tightens() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    write_file_owner_only(&path, b"a").unwrap();
    assert_eq!(mode(&path), 0o600);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    write_file_owner_only(&path, b"b").unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(std::fs::read(&path).unwrap(), b"b");
}
