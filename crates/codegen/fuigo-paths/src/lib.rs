//! Type-safe path wrappers for absolute and relative UTF-8 paths.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Error returned when creating an [`AbsPathBuf`] from an invalid path.
#[derive(Debug, thiserror::Error)]
pub enum AbsPathError {
    #[error("Path is not absolute: {input}")]
    NotAbsolute { input: String },
    #[error("Path is not valid UTF-8: {0}")]
    NotUtf8(std::path::PathBuf),
}

/// Error returned when creating a [`RelPathBuf`] from an invalid path.
#[derive(Debug, thiserror::Error)]
pub enum RelPathError {
    #[error("Path is not relative: {input}")]
    NotRelative { input: String },
    #[error("Path is not valid UTF-8: {0}")]
    NotUtf8(std::path::PathBuf),
}

/// Convert a path to absolute given a root directory.
///
/// For absolute paths, the `root` is ignored. Relative paths are joined with `root`.
pub trait ToAbsPath {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path>;
}

/// Convert an absolute path to relative by stripping the root prefix.
///
/// Returns the path unchanged if not under `root`.
/// For strict validation, use [`RelPathBuf::from_absolute`] instead.
pub fn to_relative_path(root: &Path, abs_path: &Path) -> PathBuf {
    abs_path
        .strip_prefix(root)
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| abs_path.to_path_buf())
}

/// Convert a relative path to absolute by joining with root.
pub fn from_relative_path(root: &Path, rel_path: &Path) -> PathBuf {
    if rel_path.is_absolute() {
        rel_path.to_path_buf()
    } else {
        root.join(rel_path)
    }
}

/// Separates a [`path_key`]'s lossy spelling from the raw path it encodes.
const RAW_KEY_MARKER: &str = "\u{FFFD}#";

/// The text a folder is recorded under: a session's `cwd`, its history bucket, its grant store.
///
/// A UTF-8 path is its own text, exactly as before. Any other path is its lossy spelling, [`RAW_KEY_MARKER`] and the
/// raw OS path in hex (bytes on Unix, UTF-16 units on Windows), so two folders whose names differ only in bytes
/// that are not UTF-8 never share a key. A UTF-8 path that contains the marker is encoded too, so keys stay unique.
/// [`path_from_key`] gives the real path back.
pub fn path_key(path: &Path) -> String {
    match path.to_str() {
        Some(text) if !text.contains(RAW_KEY_MARKER) => text.to_owned(),
        _ => format!(
            "{}{RAW_KEY_MARKER}{}",
            path.to_string_lossy(),
            raw_hex(path.as_os_str())
        ),
    }
}

/// The real path a [`path_key`] names. Text that is not an encoded key (any plain path) is its own path.
pub fn path_from_key(key: &str) -> PathBuf {
    key.rsplit_once(RAW_KEY_MARKER)
        .and_then(|(_, hex)| os_from_hex(hex))
        .map(PathBuf::from)
        .filter(|path| path_key(path) == key)
        .unwrap_or_else(|| PathBuf::from(key))
}

#[cfg(unix)]
fn raw_hex(os: &OsStr) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    os.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(unix)]
fn os_from_hex(hex: &str) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt as _;
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(std::ffi::OsString::from_vec(bytes))
}

#[cfg(windows)]
fn raw_hex(os: &OsStr) -> String {
    use std::os::windows::ffi::OsStrExt as _;
    os.encode_wide().map(|u| format!("{u:04x}")).collect()
}

#[cfg(windows)]
fn os_from_hex(hex: &str) -> Option<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt as _;
    let units = (0..hex.len())
        .step_by(4)
        .map(|i| u16::from_str_radix(hex.get(i..i + 4)?, 16).ok())
        .collect::<Option<Vec<u16>>>()?;
    Some(std::ffi::OsString::from_wide(&units))
}

/// Resolve `.` and `..` components without touching the filesystem.
///
/// Use only for lexical display or containment.
/// If `b` is a symlink, normalizing `a/b/../c` can name a different filesystem target than the OS would resolve from the original spelling.
/// Filesystem consumers must preserve the original path or deliberately canonicalize it before use.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir) => {}
                _ => components.push(component),
            },
            _ => components.push(component),
        }
    }
    if components.is_empty() {
        PathBuf::from(".")
    } else {
        components.into_iter().collect()
    }
}

/// The one ordinary path of the existing file `path` names, links followed, as the system itself gives it (`fsgetpath`,
/// by device and inode): macOS accepts several spellings of a path that `realpath` returns unchanged. Nothing is opened,
/// so a FIFO, a device and a file without read permission are safe to ask about. `None` when the system has no name to
/// give (no such file, or a volume without this lookup, such as `/dev`): the caller keeps the name it has.
/// A hard-linked file named by its inode is out of scope: the system picks one of its names.
#[cfg(target_os = "macos")]
pub fn system_name(path: &Path) -> Option<PathBuf> {
    use std::os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _};
    unsafe extern "C" {
        // `<sys/fsgetpath.h>`, macOS 10.13. `fsid_t` is two 32-bit integers; the first is the `st_dev` of its files.
        fn fsgetpath(buf: *mut u8, len: usize, fsid: *const [i32; 2], inode: u64) -> isize;
    }
    let mut meta = std::fs::metadata(path).ok()?;
    let mut leaf = None;
    // The system may answer with another name of a hard-linked file, so such a file is named through its folder.
    if !meta.is_dir()
        && meta.nlink() > 1
        && !path.is_symlink()
        && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
        && let Ok(folder) = std::fs::metadata(folder)
    {
        meta = folder;
        leaf = Some(name);
    }
    let fsid = [meta.dev() as i32, 0];
    let mut buf = [0u8; 4096];
    // SAFETY: `fsgetpath` writes at most `buf.len()` bytes into `buf` and only reads `fsid`; both outlive the call.
    let written = unsafe { fsgetpath(buf.as_mut_ptr(), buf.len(), &fsid, meta.ino()) };
    if written <= 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?;
    let name = PathBuf::from(OsStr::from_bytes(name.to_bytes()));
    Some(match leaf {
        Some(leaf) => name.join(leaf),
        None => name,
    })
}

/// Only macOS has spellings that `canonicalize` returns unchanged.
#[cfg(not(target_os = "macos"))]
pub fn system_name(_path: &Path) -> Option<PathBuf> {
    None
}

/// An absolute path.
///
/// The real path is kept as an OS path, so a folder whose name is not UTF-8 still works. `text` is its lossy
/// UTF-8 spelling, used only by the `&str` views (display, keys); anything that touches the file system uses `as_path`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct AbsPathBuf {
    path: PathBuf,
    text: String,
}

impl AbsPathBuf {
    fn from_path(path: PathBuf) -> Self {
        let text = path.to_string_lossy().into_owned();
        Self { path, text }
    }

    /// Create from a PathBuf. Errors if not absolute.
    pub fn new(path: std::path::PathBuf) -> Result<Self, AbsPathError> {
        if !path.is_absolute() {
            return Err(AbsPathError::NotAbsolute {
                input: path.display().to_string(),
            });
        }
        Ok(Self::from_path(path))
    }

    /// Lossy UTF-8 spelling: for display and keys, never for opening files.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The text this folder is recorded under: [`path_key`]. Equals [`Self::as_str`] for a UTF-8 path.
    pub fn key(&self) -> String {
        path_key(&self.path)
    }

    pub fn as_path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn to_path_buf(&self) -> std::path::PathBuf {
        self.path.clone()
    }

    pub fn into_string(self) -> String {
        self.text
    }

    pub fn join(&self, path: impl AsRef<str>) -> Self {
        Self::from_path(self.path.join(path.as_ref()))
    }

    pub fn is_dir(&self) -> bool {
        self.path.is_dir()
    }

    /// Check if `self` contains `path` (normalizing `.`/`..`).
    pub fn contains_path(&self, path: &AbsPathBuf) -> bool {
        normalize_lexically(path.as_path()).starts_with(self.as_path())
    }
}

impl std::fmt::Display for AbsPathBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl AsRef<str> for AbsPathBuf {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl AsRef<std::path::Path> for AbsPathBuf {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}

impl AsRef<OsStr> for AbsPathBuf {
    fn as_ref(&self) -> &OsStr {
        self.path.as_os_str()
    }
}

impl ToAbsPath for AbsPathBuf {
    fn to_abs_path(&self, _root: &Path) -> Cow<'_, Path> {
        Cow::Borrowed(self.as_path())
    }
}

impl ToAbsPath for &AbsPathBuf {
    fn to_abs_path(&self, _root: &Path) -> Cow<'_, Path> {
        Cow::Borrowed(self.as_path())
    }
}

impl ToAbsPath for &Path {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        if self.is_absolute() {
            Cow::Borrowed(self)
        } else {
            Cow::Owned(root.join(self))
        }
    }
}

impl ToAbsPath for &PathBuf {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        if self.is_absolute() {
            Cow::Borrowed(self.as_path())
        } else {
            Cow::Owned(root.join(self))
        }
    }
}

impl ToAbsPath for &str {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        let path = Path::new(self);
        if path.is_absolute() {
            Cow::Owned(path.to_path_buf())
        } else {
            Cow::Owned(root.join(path))
        }
    }
}

impl ToAbsPath for String {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        let path = Path::new(self);
        if path.is_absolute() {
            Cow::Owned(path.to_path_buf())
        } else {
            Cow::Owned(root.join(path))
        }
    }
}

/// A relative UTF-8 path. Serializes to/from string via serde.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
#[repr(transparent)]
pub struct RelPathBuf(camino::Utf8PathBuf);

impl RelPathBuf {
    /// Create from a string or PathBuf. Errors if absolute or not UTF-8.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, RelPathError> {
        let path = path.into();
        // `D:foo` and `\foo` are not absolute on Windows, but they do not stay under a root either.
        let rooted = path.components().any(|part| {
            matches!(
                part,
                std::path::Component::Prefix(_) | std::path::Component::RootDir
            )
        });
        if path.is_absolute() || rooted {
            return Err(RelPathError::NotRelative {
                input: path.display().to_string(),
            });
        }
        match camino::Utf8PathBuf::from_path_buf(path) {
            Ok(utf8) => Ok(Self(utf8)),
            Err(p) => Err(RelPathError::NotUtf8(p)),
        }
    }

    /// Create by stripping the root prefix. Errors if the path is not under root.
    pub fn from_absolute(root: &Path, abs_path: &Path) -> Result<Self, RelPathError> {
        let relative = abs_path
            .strip_prefix(root)
            .map_err(|_| RelPathError::NotRelative {
                input: abs_path.display().to_string(),
            })?;

        Self::new(relative)
    }

    /// Join with root to get absolute path.
    pub fn to_absolute(&self, root: &Path) -> PathBuf {
        root.join(&self.0)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn as_path(&self) -> &std::path::Path {
        self.0.as_std_path()
    }

    pub fn to_path_buf(&self) -> PathBuf {
        self.as_path().to_path_buf()
    }

    pub fn into_string(self) -> String {
        self.0.into_string()
    }
}

impl std::fmt::Display for RelPathBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl AsRef<str> for RelPathBuf {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl AsRef<Path> for RelPathBuf {
    fn as_ref(&self) -> &Path {
        self.0.as_std_path()
    }
}

impl AsRef<OsStr> for RelPathBuf {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

impl ToAbsPath for RelPathBuf {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        Cow::Owned(self.to_absolute(root))
    }
}

impl ToAbsPath for &RelPathBuf {
    fn to_abs_path(&self, root: &Path) -> Cow<'_, Path> {
        Cow::Owned(self.to_absolute(root))
    }
}

impl TryFrom<&str> for RelPathBuf {
    type Error = RelPathError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::new(PathBuf::from(s))
    }
}

impl TryFrom<String> for RelPathBuf {
    type Error = RelPathError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(PathBuf::from(s))
    }
}

impl TryFrom<camino::Utf8PathBuf> for RelPathBuf {
    type Error = RelPathError;

    fn try_from(path: camino::Utf8PathBuf) -> Result<Self, Self::Error> {
        Self::new(path.into_std_path_buf())
    }
}

impl From<RelPathBuf> for String {
    fn from(path: RelPathBuf) -> Self {
        path.0.into_string()
    }
}

impl From<RelPathBuf> for camino::Utf8PathBuf {
    fn from(path: RelPathBuf) -> Self {
        path.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unproven off Windows: a drive-relative or rooted path is not relative there.
    #[cfg(windows)]
    #[test]
    fn rel_path_rejects_drive_relative_and_rooted_paths() {
        assert!(RelPathBuf::new("D:foo").is_err());
        assert!(RelPathBuf::new("\\foo").is_err());
        assert!(RelPathBuf::try_from(camino::Utf8PathBuf::from("D:foo")).is_err());
        assert!(RelPathBuf::new("src/a.rs").is_ok());
    }

    #[test]
    fn test_abs_path_buf_new_relative_fails() {
        let result = AbsPathBuf::new(PathBuf::from("relative/path"));
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn abs_path_buf_keeps_a_non_utf8_path() {
        use std::os::unix::ffi::OsStringExt;
        let raw = PathBuf::from(std::ffi::OsString::from_vec(b"/a/bad\xffdir".to_vec()));
        let abs = AbsPathBuf::new(raw.clone()).unwrap();
        assert_eq!(abs.as_path(), raw);
        assert_eq!(abs.as_str(), "/a/bad\u{fffd}dir");
        assert_eq!(abs.join("x").as_path(), raw.join("x"));
    }

    /// Pin: a UTF-8 path's key is its plain spelling, so nothing recorded under it moves.
    #[test]
    fn path_key_of_a_utf8_path_is_its_text() {
        for text in ["/w/plain dir", "/w/a\u{FFFD}b", "relative", ""] {
            assert_eq!(path_key(Path::new(text)), text);
            assert_eq!(path_from_key(text), PathBuf::from(text));
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_twins_get_distinct_keys_that_round_trip() {
        use std::os::unix::ffi::OsStringExt;
        let twin = |raw: &[u8]| PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
        let (ff, fe) = (twin(b"/w/a\xffb"), twin(b"/w/a\xfeb"));
        let (ff_key, fe_key) = (path_key(&ff), path_key(&fe));
        assert_ne!(ff_key, fe_key);
        assert!(ff_key.starts_with("/w/a\u{FFFD}b"), "{ff_key}");
        assert_eq!(path_from_key(&ff_key), ff);
        assert_eq!(path_from_key(&fe_key), fe);
        assert_eq!(AbsPathBuf::new(ff.clone()).unwrap().key(), ff_key);
    }

    /// A UTF-8 path that already looks like a key is encoded as well, so it never collides with the folder it imitates.
    #[cfg(unix)]
    #[test]
    fn a_utf8_path_spelled_like_a_key_keeps_its_own_key() {
        use std::os::unix::ffi::OsStringExt;
        let odd = PathBuf::from(std::ffi::OsString::from_vec(b"/w/a\xffb".to_vec()));
        let imitation = PathBuf::from(path_key(&odd));
        assert_ne!(path_key(&imitation), path_key(&odd));
        assert_eq!(path_from_key(&path_key(&imitation)), imitation);
        // A recorded key that is not a real encoding reads back as the plain path it spells.
        assert_eq!(
            path_from_key("/w/x\u{FFFD}#zz"),
            PathBuf::from("/w/x\u{FFFD}#zz")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_abs_path_buf_contains_path() {
        let cwd = AbsPathBuf::new(PathBuf::from("/a/b")).unwrap();

        assert!(cwd.contains_path(&AbsPathBuf::new("/a/b/c".into()).unwrap()));
        assert!(cwd.contains_path(&AbsPathBuf::new("/a/b/c/d".into()).unwrap()));

        // exactly cwd
        assert!(cwd.contains_path(&AbsPathBuf::new("/a/b".into()).unwrap()));

        // path that escapes via parent
        assert!(!cwd.contains_path(&AbsPathBuf::new("/a/b/..".into()).unwrap()));
        assert!(!cwd.contains_path(&AbsPathBuf::new("/a/b/../c".into()).unwrap()));

        // Going above root and back normalizes to a path under cwd
        assert!(cwd.contains_path(&AbsPathBuf::new("/a/b/../../../a/b".into()).unwrap()));
        // Extra `..` components above root still normalize to root level
        assert!(!cwd.contains_path(&AbsPathBuf::new("/a/b/../../../../../c".into()).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn contains_path_does_not_normalize_the_stored_root() {
        let non_normalized_root = AbsPathBuf::new(PathBuf::from("/a/b/..")).unwrap();
        let candidate = AbsPathBuf::new(PathBuf::from("/a/c")).unwrap();

        assert!(!non_normalized_root.contains_path(&candidate));
    }

    #[cfg(unix)]
    #[test]
    fn lexical_normalize_resolves_dot_segments_without_filesystem_access() {
        assert_eq!(
            normalize_lexically(Path::new("/work/project/src/./nested/../main.rs")),
            PathBuf::from("/work/project/src/main.rs")
        );
        assert_eq!(
            normalize_lexically(Path::new("../outside/./file.rs")),
            PathBuf::from("../outside/file.rs")
        );
        assert_eq!(normalize_lexically(Path::new("src/..")), PathBuf::from("."));
        assert_eq!(
            normalize_lexically(Path::new("/../../tmp")),
            PathBuf::from("/tmp")
        );
    }

    #[cfg(windows)]
    #[test]
    fn lexical_normalize_preserves_windows_prefixes() {
        assert_eq!(
            normalize_lexically(Path::new(r"C:\work\project\..\file.rs")),
            PathBuf::from(r"C:\work\file.rs")
        );
        assert_eq!(
            normalize_lexically(Path::new(r"C:\..\file.rs")),
            PathBuf::from(r"C:\file.rs")
        );
        assert_eq!(
            normalize_lexically(Path::new(r"C:..\outside.rs")),
            PathBuf::from(r"C:..\outside.rs")
        );
    }

    #[test]
    fn test_rel_path_buf_new_absolute_fails() {
        let result = RelPathBuf::new("/absolute/path");
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_rel_path_buf_from_absolute() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/home/user/project/src/main.rs");
        let rel = RelPathBuf::from_absolute(root, abs).unwrap();
        assert_eq!(rel.as_str(), "src/main.rs");
    }

    #[cfg(unix)]
    #[test]
    fn test_rel_path_buf_from_absolute_not_under_root() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/other/path/file.rs");
        let result = RelPathBuf::from_absolute(root, abs);
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_rel_path_buf_to_absolute() {
        let rel = RelPathBuf::new("src/main.rs").unwrap();
        let root = Path::new("/home/user/project");
        assert_eq!(
            rel.to_absolute(root),
            PathBuf::from("/home/user/project/src/main.rs")
        );
    }

    #[test]
    fn test_rel_path_buf_conversions() {
        let rel = RelPathBuf::new("src/main.rs").unwrap();

        // Into String
        let rel_str: String = rel.clone().into();
        assert_eq!(rel_str, "src/main.rs");

        // TryFrom String
        let rel_from_str: RelPathBuf = "src/main.rs".try_into().unwrap();
        assert_eq!(rel_from_str, rel);
    }

    // Tests for helper functions

    #[cfg(unix)]
    #[test]
    fn test_to_relative_path_under_root() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/home/user/project/src/main.rs");
        assert_eq!(to_relative_path(root, abs), PathBuf::from("src/main.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn test_to_relative_path_not_under_root() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/other/path/file.rs");
        assert_eq!(
            to_relative_path(root, abs),
            PathBuf::from("/other/path/file.rs")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_to_relative_path_exact_root() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/home/user/project");
        assert_eq!(to_relative_path(root, abs), PathBuf::from(""));
    }

    #[cfg(unix)]
    #[test]
    fn test_from_relative_path_relative() {
        let root = Path::new("/home/user/project");
        let rel = Path::new("src/main.rs");
        assert_eq!(
            from_relative_path(root, rel),
            PathBuf::from("/home/user/project/src/main.rs")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_from_relative_path_already_absolute() {
        let root = Path::new("/home/user/project");
        let abs = Path::new("/other/path/file.rs");
        assert_eq!(
            from_relative_path(root, abs),
            PathBuf::from("/other/path/file.rs")
        );
    }

    // Tests for serde serialization

    #[test]
    fn test_rel_path_buf_serde_roundtrip() {
        let rel = RelPathBuf::new("src/main.rs").unwrap();
        let json = serde_json::to_string(&rel).unwrap();
        assert_eq!(json, "\"src/main.rs\"");

        let deserialized: RelPathBuf = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, rel);
    }

    #[test]
    fn test_rel_path_buf_serde_absolute_fails() {
        let json = "\"/absolute/path\"";
        let result: Result<RelPathBuf, _> = serde_json::from_str(json);
        assert!(result.is_err());
    }

    // Tests for ToAbsPath on &str

    #[cfg(unix)]
    #[test]
    fn test_to_abs_path_str_relative() {
        let root = Path::new("/home/user");
        let path: &str = "src/main.rs";
        let abs = path.to_abs_path(root);
        assert_eq!(abs.as_ref(), Path::new("/home/user/src/main.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn test_to_abs_path_str_absolute() {
        let root = Path::new("/home/user");
        let path: &str = "/other/path";
        let abs = path.to_abs_path(root);
        assert_eq!(abs.as_ref(), Path::new("/other/path"));
    }
}

#[allow(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "test code: fixtures in a test-owned temp dir; mkfifo is waited on; a skipped spelling is reported"
)]
#[cfg(all(test, target_os = "macos"))]
mod system_name_tests {
    use super::system_name;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// A fresh folder under the temp dir, by its ordinary name, removed at the end.
    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("SystemName-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(std::fs::canonicalize(dir).unwrap())
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every spelling of `path` this volume accepts (a case-sensitive or external one lacks some).
    fn spellings(path: &Path) -> Vec<String> {
        let (text, meta) = (path.to_str().unwrap(), std::fs::metadata(path).unwrap());
        let mut all = vec![
            text.to_owned(),
            text.to_uppercase(),
            format!("/System/Volumes/Data{text}"),
            format!("/.nofollow{text}"),
            format!("/.nofollow/System/Volumes/Data{text}"),
            format!("/.vol/{}/{}", meta.dev(), meta.ino()),
        ];
        all.retain(|s| {
            let same =
                std::fs::metadata(s).is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()));
            if !same {
                println!("skipped, this volume does not accept it: {s}");
            }
            same
        });
        all
    }

    #[test]
    fn every_spelling_of_every_kind_of_file_has_one_name() {
        let dir = Dir::new("kinds");
        let at = |name: &str| dir.0.join(name);
        for name in ["Plain.txt", "Unreadable.txt", "Linked.txt"] {
            std::fs::write(at(name), "x").unwrap();
        }
        std::fs::create_dir(at("Folder")).unwrap();
        std::fs::hard_link(at("Linked.txt"), at("Folder/Other.txt")).unwrap();
        std::fs::set_permissions(at("Unreadable.txt"), PermissionsExt::from_mode(0o000)).unwrap();
        let fifo = std::process::Command::new("/usr/bin/mkfifo")
            .arg(at("Fifo"))
            .status();
        assert!(fifo.unwrap().success());
        // A FIFO with no writer would hang an open; the test ending at all is the proof that nothing opens it.
        for name in ["Plain.txt", "Unreadable.txt", "Fifo", "Folder"] {
            for spelling in spellings(&at(name)) {
                assert_eq!(
                    system_name(Path::new(&spelling)),
                    Some(at(name)),
                    "{spelling}"
                );
            }
        }
        // A hard-linked file keeps the name it was asked by, not its other one.
        for name in ["Linked.txt", "Folder/Other.txt"] {
            assert_eq!(system_name(&at(name)), Some(at(name)));
        }
    }

    #[test]
    fn no_name_for_a_missing_file_or_a_device() {
        assert_eq!(system_name(Path::new("/no/such/file")), None);
        assert_eq!(system_name(Path::new("/dev/null")), None);
    }
}
