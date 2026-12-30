use std::env::consts::{ARCH, OS};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use fuigo_config::fs_atomic::stage_atomically;
use fuigo_extra_ca::public_download::PublicDownloadClient;
use fuigo_file_lock::{LockOptions, LockedFile, lock_file};
use futures::TryStreamExt;
use futures::io::{AllowStdIo, AsyncRead};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub fn desktop_env() -> Vec<(&'static str, std::ffi::OsString)> {
    let mut env = vec![
        ("DO_NOT_TRACK", "1".into()),
        ("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0".into()),
        ("CUA_DRIVER_RS_UPDATE_CHECK", "false".into()),
        // Without it a failed Mac picture falls back to a system tool that asks for permissions and leaves a file.
        ("CUA_DRIVER_DISABLE_SCREENCAPTURE", "1".into()),
    ];
    // Keep driver state under the same lease as desktop input, including during Stop.
    if let Some(dir) = crate::lock::ScreenLock::scratch_path() {
        env.push(("CUA_DRIVER_RS_HOME", dir.clone().into_os_string()));
        env.push(("CUA_DRIVER_TELEMETRY_HOME", dir.into_os_string()));
    }
    env
}

pub fn browser_env() -> [(&'static str, &'static str); 2] {
    [
        ("AGENT_BROWSER_FLOW_AUTO", "0"),
        ("AGENT_BROWSER_NO_VERSION_CHECK", "1"),
    ]
}

type Files = &'static [&'static str];

#[derive(Clone)]
pub struct Release {
    version: &'static str,
    url: String,
    pin: Option<(u64, String)>,
    files: Files,
}

pub fn desktop() -> Release {
    let version = if cfg!(all(windows, target_arch = "x86_64")) {
        "0.88.0"
    } else {
        "0.87.0"
    };
    // Builds with fixes that are not in an official release yet; other platforms use the official file.
    let fixed = |n: u8, target: &str| {
        format!(
            "https://github.com/FerroxLabs/ttw-releases/releases/download/driver-{version}-ttw.{n}/cua-driver-rs-{version}-ttw.{n}-{target}"
        )
    };
    let official = |target: &str| {
        format!(
            "https://github.com/trycua/cua/releases/download/cua-driver-rs-v{version}/cua-driver-rs-{version}-{target}"
        )
    };
    let (url, pin) = match (OS, ARCH) {
        ("macos", "x86_64" | "aarch64") => (
            fixed(4, "darwin-universal-binary.tar.gz"),
            Some((
                22_708_330,
                "7d0eb1ce6f1475d7ed843a6e7829da31a9fc48724ee27466695c57774b3bbda5",
            )),
        ),
        ("linux", "x86_64") => (
            fixed(1, "linux-x86_64.tar.gz"),
            Some((
                27_068_236,
                "e38d566593fa09a7f99cb6ba861babf8003cb2aaaf8f615808a8f76c19545e51",
            )),
        ),
        ("linux", "aarch64") => (
            official("linux-arm64-binary.tar.gz"),
            Some((
                25_468_116,
                "3891e5b76ecb86f8247401942aecf3a82b31945206a0191abf8e8754fc104003",
            )),
        ),
        ("windows", "x86_64") => (
            fixed(1, "windows-x86_64.zip"),
            Some((
                24_621_872,
                "63561c311dc0b0f3c9d10c6332ea31029afc797b9f762daacbd1193ea89b73af",
            )),
        ),
        ("windows", "aarch64") => (
            official("windows-arm64-binary.zip"),
            Some((
                25_421_300,
                "eb7b1fbc833bce6b3f945f1b87991db46761fc86867047ee725ef019e38ffcad",
            )),
        ),
        _ => (String::new(), None),
    };
    Release {
        version,
        pin: pin.map(|(size, sha256): (u64, &str)| (size, sha256.into())),
        url,
        files: if cfg!(windows) {
            &["cua-driver.exe", "cua-driver-uia.exe"]
        } else {
            &["cua-driver"]
        },
    }
}

const BROWSER_VERSION: &str = "0.45.1";

pub fn browser() -> Release {
    let version = BROWSER_VERSION;
    let (target, pin) = match (OS, ARCH) {
        ("macos", "x86_64") => (
            "darwin-x64",
            Some((
                24_859_704,
                "8bedfd15ffc822f171ea835272d2afb0524489ecbf1204ea4d52d8c8dcf17e7b",
            )),
        ),
        ("macos", "aarch64") => (
            "darwin-arm64",
            Some((
                22_435_504,
                "2d066f18d715ef7e89eb5bd4026cd2a266e9532c9e1dcd07fe018bdf87183fc7",
            )),
        ),
        ("linux", "x86_64") if cfg!(target_env = "musl") => (
            "linux-musl-x64",
            Some((
                25_722_712,
                "34c35e3092926ac095dc36a1772980463a1d10012d2a93699bc253869b013a55",
            )),
        ),
        ("linux", "aarch64") if cfg!(target_env = "musl") => (
            "linux-musl-arm64",
            Some((
                22_382_408,
                "e3557e14509dcdb6cbdc18d8c740a1dd95470e185d54ee555aea28c2164d8c5d",
            )),
        ),
        ("linux", "x86_64") => (
            "linux-x64",
            Some((
                26_023_056,
                "02a8212b11c45807eea77cee4dd3cd394f5b7574106d3b7f9d289fc23b934603",
            )),
        ),
        ("linux", "aarch64") => (
            "linux-arm64",
            Some((
                22_664_632,
                "dfb777dc8730ed24ddbb9f832265307d3027c302660a04bd6c83f60fc7dc78c3",
            )),
        ),
        ("windows", "x86_64") => (
            "win32-x64.exe",
            Some((
                25_354_752,
                "a90d64f8b010b0fcba570b4835ccbf8e5b6ca3b0ac9bc325ecb03fa96b19fa29",
            )),
        ),
        _ => ("", None),
    };
    let base = "https://github.com/vercel-labs/agent-browser/releases/download";
    Release {
        version,
        pin: pin.map(|(size, sha256): (u64, &str)| (size, sha256.into())),
        url: format!("{base}/v{version}/agent-browser-{target}"),
        files: if cfg!(windows) {
            &["agent-browser.exe"]
        } else {
            &["agent-browser"]
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Unavailable,
    Missing,
    Outdated,
    Current,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    trial: Option<Build>,
    stable: Option<Build>,
}

#[derive(Deserialize, Serialize)]
struct Build {
    id: Uuid,
    version: String,
    sha256: String,
    files: Vec<Stamp>,
}

fn digest(mut input: impl Read) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut input, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

const DOWNLOAD_FAILED: &str = "Driver download failed or timed out. Check your connection, proxy and trusted certificates, then try again.";
const MAX_FILE: u64 = 256 * 1024 * 1024;

const SCANNING: &str =
    "Another program is using the driver. Let any virus scan finish, then try again.";

const SHARING_DELAYS: [u64; 3] = [50, 150, 300];

fn sharing_violation(e: &io::Error) -> bool {
    cfg!(windows) && e.raw_os_error() == Some(32)
}

pub fn launch_error(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<io::Error>()
        .is_some_and(sharing_violation)
    {
        SCANNING
    } else {
        "The driver could not start. Check that it is allowed to run, then try again."
    }
}

fn retry_sharing<T>(renaming_dir: bool, mut operation: impl FnMut() -> io::Result<T>) -> Result<T> {
    let mut delays = SHARING_DELAYS.into_iter();
    loop {
        match operation() {
            // Windows can report access denied when a scanner holds a file inside the directory.
            Err(e)
                if sharing_violation(&e)
                    || (cfg!(windows) && renaming_dir && e.raw_os_error() == Some(5)) =>
            {
                let Some(delay) = delays.next() else {
                    return Err(e).context(SCANNING);
                };
                std::thread::sleep(Duration::from_millis(delay));
            }
            result => return Ok(result?),
        }
    }
}

pub(crate) async fn retry_spawn<T>(
    stop: &CancellationToken,
    stopped: &'static str,
    mut spawn: impl FnMut() -> Result<T>,
) -> Result<T> {
    ensure!(!stop.is_cancelled(), stopped);
    let mut result = spawn();
    for delay in SHARING_DELAYS {
        if !result
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<io::Error>().is_some_and(sharing_violation))
        {
            break;
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => anyhow::bail!(stopped),
            _ = tokio::time::sleep(Duration::from_millis(delay)) => (),
        }
        result = spawn();
    }
    result
}

async fn copy_download(body: impl AsyncRead, file: &mut File, limit: u64) -> Result<u64> {
    use futures::io::AsyncReadExt as _;
    Ok(futures::io::copy(body.take(limit), &mut AllowStdIo::new(file)).await?)
}

fn extract(input: impl Read, path: &Path) -> Result<()> {
    let mut output = File::create_new(path)?;
    let size = io::copy(&mut input.take(MAX_FILE + 1), &mut output)?;
    ensure!((1..=MAX_FILE).contains(&size), "invalid executable size");
    #[cfg(unix)]
    output.set_permissions(fs::Permissions::from_mode(0o700))?;
    output.sync_all()?;
    Ok(())
}

fn install_lock(root: &Path) -> Result<LockedFile> {
    lock_file(&root.join("install.lock"), &LockOptions::new()).map_err(|e| {
        if e.is_busy() {
            anyhow::Error::new(e).context("Driver installation is in progress. Try again shortly.")
        } else {
            e.into()
        }
    })
}

impl Release {
    pub fn download_question(&self) -> Result<String> {
        let (bytes, _) = self
            .pin
            .as_ref()
            .context("Driver unavailable on this platform")?;
        Ok(format!(
            "Download {} {} ({bytes} bytes) from {}?",
            self.files[0], self.version, self.url
        ))
    }

    fn root(&self) -> Result<PathBuf> {
        let home = fuigo_dirs::resolve_fuigo_home().context("missing Fuigo home")?;
        Ok(std::path::absolute(home)?.join(format!("screen-{}", self.files[0])))
    }

    fn unpack(
        &self,
        dir: &Path,
        download: impl FnOnce(&mut File, u64) -> Result<u64>,
    ) -> Result<()> {
        let (bytes, sha256) = self
            .pin
            .as_ref()
            .context("not available on this platform")?;
        // at-rest: outside-roots the driver download, an unnamed file in the driver folder
        let mut file = tempfile::tempfile_in(dir)?;
        let size = download(&mut file, *bytes + 1).context(DOWNLOAD_FAILED)?;
        ensure!(size == *bytes, "wrong download size");
        file.rewind()?;
        ensure!(digest(&file)? == *sha256, "wrong download checksum");
        file.rewind()?;
        let path = dir.join(self.files[0]);
        // Some archives hold their files in a folder named like the archive.
        let folder = self.url.rsplit('/').next().unwrap_or_default();
        let folder = folder.trim_end_matches(".tar.gz").trim_end_matches(".zip");
        if self.url.ends_with(".tar.gz") {
            let nested = format!("{folder}/{}", self.files[0]);
            let gz = flate2::read::GzDecoder::new(file);
            let mut archive = tar::Archive::new(gz.take(MAX_FILE * 2));
            for entry in archive.entries()? {
                let entry = entry?;
                if [self.files[0], &nested]
                    .iter()
                    .any(|name| entry.path_bytes().as_ref() == name.as_bytes())
                {
                    let kind = entry.header().entry_type();
                    ensure!(kind == tar::EntryType::Regular, "invalid driver entry");
                    extract(entry, &path)?;
                }
            }
            ensure!(path.exists(), "missing driver entry");
        } else if self.url.ends_with(".zip") {
            let mut zip = zip::ZipArchive::new(file)?;
            for &name in self.files {
                let nested = format!("{folder}/{name}");
                let nested = zip.index_for_name(&nested).is_some().then_some(nested);
                let entry = zip.by_name(nested.as_deref().unwrap_or(name))?;
                let kind = entry.unix_mode().unwrap_or_default() & 0o170000;
                ensure!(matches!(kind, 0 | 0o100000), "invalid driver entry");
                extract(entry, &dir.join(name))?;
            }
        } else {
            extract(file, &path)?;
        }
        Ok(())
    }

    pub fn status(&self) -> Result<Status> {
        crate::lock::cleanup_scratch();
        if self.pin.is_none() {
            return Ok(Status::Unavailable);
        }
        self.status_in(&self.root()?)
    }

    fn status_in(&self, root: &Path) -> Result<Status> {
        let lock = root
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
            .then(|| install_lock(root).ok())
            .flatten();
        let state = State::read(root)?;
        if lock.is_some() {
            state.prune_unused(root, self.files);
        }
        Ok(match state.current() {
            None => Status::Missing,
            // Nothing is left to start, so fetching it again needs the owner's yes.
            Some(_)
                if ![&state.trial, &state.stable]
                    .into_iter()
                    .flatten()
                    .any(|b| b.dir(root).join(self.files[0]).exists()) =>
            {
                Status::Missing
            }
            Some(build)
                if (build.pinned(self) || build.newer(self))
                    && build.valid(&build.dir(root), self.files, false) =>
            {
                Status::Current
            }
            _ => Status::Outdated,
        })
    }

    /// Use a blocking worker after consent. A verified previous release can start while we update.
    pub fn fetch(&self) -> Result<Installation> {
        self.fetch_cancellable(CancellationToken::new())
    }

    pub fn fetch_cancellable(&self, cancel: CancellationToken) -> Result<Installation> {
        self.fetch_in(self.root()?, cancel)
    }

    fn fetch_in(&self, root: PathBuf, cancel: CancellationToken) -> Result<Installation> {
        self.pin
            .as_ref()
            .context("not available on this platform")?;
        fuigo_dirs::ensure_private_home(root.parent().context("missing Fuigo home")?)?;
        let url = self.url.clone();
        self.for_launch(root, move |file, limit| {
            let transfer = async {
                let client = PublicDownloadClient::new(Duration::from_secs(120))?;
                let response = client.get(&url).await?;
                let status = response.status();
                ensure!(status.is_success(), "download failed: {status}");
                let body = response
                    .bytes_stream()
                    .map_err(io::Error::other)
                    .into_async_read();
                copy_download(body, file, limit).await
            };
            // The updater can run on a standalone thread without a Tokio runtime.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(cancel.run_until_cancelled(transfer));
            runtime.shutdown_background();
            result.context("Driver download cancelled")?
        })
    }

    fn for_launch(
        &self,
        root: PathBuf,
        download: impl FnOnce(&mut File, u64) -> Result<u64> + Send + 'static,
    ) -> Result<Installation> {
        let state = State::read(&root)?;
        if let Some(build) = &state.stable
            && (build.version != self.version || build.pinned(self))
            && build.valid(&build.dir(&root), self.files, true)
            && let Ok(running) = Running::open(build.dir(&root).join(self.files[0]), &build.version)
            // A concurrent promotion may have retired this build before we got its lease.
            && State::read(&root)?.stable.is_some_and(|b| b.id == build.id)
        {
            let newer = build.version != self.version && build.newer(self);
            if build.version != self.version
                && !newer
                && let Ok(lock) = install_lock(&root)
            {
                let mut state = State::read(&root)?;
                if !state.has_newer(self) {
                    if state
                        .current()
                        .is_some_and(|b| b.matches(&root, self, true))
                    {
                        return self.installation(root, state, lock);
                    }
                    let release = self.clone();
                    let target = root.clone();
                    let _ = std::thread::Builder::new().spawn(move || {
                        let _ = release.stage(&target, &mut state, download, lock);
                    });
                }
            }
            return Ok(Installation {
                root,
                state: State::default(),
                newer,
                running,
                files: self.files,
                _lock: None,
            });
        }
        self.prepare(root, download)
    }

    fn prepare(
        &self,
        root: PathBuf,
        download: impl FnOnce(&mut File, u64) -> Result<u64>,
    ) -> Result<Installation> {
        fuigo_dirs::ensure_private_home(&root)?;
        ensure!(
            root.symlink_metadata()?.is_dir(),
            "invalid install directory"
        );
        let mut lock = install_lock(&root)?;
        let mut state = State::read(&root)?;
        ensure!(
            !state.has_newer(self),
            "A newer driver is installed. Update Fuigo and try again."
        );
        if !state
            .current()
            .is_some_and(|b| b.matches(&root, self, true))
        {
            lock = self.stage(&root, &mut state, download, lock)?;
        }
        self.installation(root, state, lock)
    }

    fn stage(
        &self,
        root: &Path,
        state: &mut State,
        download: impl FnOnce(&mut File, u64) -> Result<u64>,
        lock: LockedFile,
    ) -> Result<LockedFile> {
        let stage = tempfile::Builder::new()
            .prefix("stage-")
            .rand_bytes(10)
            // at-rest: outside-roots the driver folder, where a download is unpacked
            .tempdir_in(root)?;
        let lease = File::create_new(stage.path().join("lease"))?;
        lease.try_lock()?;
        // A first download can outlive its caller. Only confirm publishes it.
        let first = state.current().is_none();
        let lock = (!first).then_some(lock);
        self.unpack(stage.path(), download)?;
        let build = Build {
            id: Uuid::new_v4(),
            version: self.version.into(),
            sha256: self.pin.as_ref().context("missing driver pin")?.1.clone(),
            files: inspect(stage.path(), self.files, true)?,
        };
        let lock = match lock {
            Some(lock) => lock,
            None => {
                let lock = install_lock(root)?;
                ensure!(
                    State::read(root)?.current().is_none(),
                    "Driver already installed. Try again."
                );
                lock
            }
        };
        lease.unlock()?;
        drop(lease);
        let dir = build.dir(root);
        retry_sharing(true, || fs::rename(stage.path(), &dir))?;
        let old = state.trial.replace(build);
        if !first && let Err(error) = state.save(root, old) {
            let _ = fs::remove_dir_all(dir);
            return Err(error);
        }
        Ok(lock)
    }

    fn installation(&self, root: PathBuf, state: State, lock: LockedFile) -> Result<Installation> {
        let dir = state.current().context("missing installation")?.dir(&root);
        Ok(Installation {
            root,
            running: Running::open(dir.join(self.files[0]), self.version)?,
            _lock: state.trial.is_some().then_some(lock),
            state,
            newer: false,
            files: self.files,
        })
    }
}

impl Build {
    fn dir(&self, root: &Path) -> PathBuf {
        root.join(self.id.to_string())
    }

    fn newer(&self, release: &Release) -> bool {
        let version = |s: &str| {
            s.split('.')
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>()
        };
        matches!((version(&self.version), version(release.version)), (Ok(a), Ok(b)) if a > b)
    }

    fn pinned(&self, release: &Release) -> bool {
        self.version == release.version
            && release
                .pin
                .as_ref()
                .is_some_and(|(_, sha)| *sha == self.sha256)
    }

    fn matches(&self, root: &Path, release: &Release, verify: bool) -> bool {
        self.pinned(release) && self.valid(&self.dir(root), release.files, verify)
    }

    fn valid(&self, dir: &Path, names: Files, verify: bool) -> bool {
        let Ok(actual) = inspect(dir, names, verify) else {
            return false;
        };
        actual.len() == self.files.len()
            && actual
                .iter()
                .zip(&self.files)
                .all(|(a, b)| a.0 == b.0 && a.1 == b.1 && (!verify || a.2 == b.2))
    }
}

type Stamp = (u64, SystemTime, String);

fn inspect(dir: &Path, names: Files, verify: bool) -> Result<Vec<Stamp>> {
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid build directory");
    ensure!(
        dir.join("lease").symlink_metadata()?.is_file(),
        "invalid lease"
    );
    let mut stamps = Vec::new();
    for &name in names {
        let path = dir.join(name);
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && (1..=MAX_FILE).contains(&meta.len()),
            "invalid executable"
        );
        #[cfg(unix)]
        ensure!(meta.permissions().mode() & 0o100 != 0, "not executable");
        let hash = if verify {
            digest(retry_sharing(false, || File::open(&path))?.take(MAX_FILE + 1))?
        } else {
            String::new()
        };
        stamps.push((meta.len(), meta.modified()?, hash));
    }
    Ok(stamps)
}

impl State {
    fn has_newer(&self, release: &Release) -> bool {
        self.stable
            .iter()
            .chain(&self.trial)
            .any(|b| b.newer(release))
    }

    fn prune_unused(&self, root: &Path, files: Files) {
        let Ok(entries) = root.read_dir() else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let stage = name
                .strip_prefix("stage-")
                .is_some_and(|s| s.len() == 10 && s.bytes().all(|b| b.is_ascii_alphanumeric()));
            if !stage {
                let Ok(id) = Uuid::parse_str(name) else {
                    continue;
                };
                if id.to_string() != name
                    || id.get_version_num() != 4
                    || self.stable.iter().chain(&self.trial).any(|b| b.id == id)
                {
                    continue;
                }
            }
            if !path.symlink_metadata().is_ok_and(|m| m.is_dir())
                || !path
                    .join("lease")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == 0)
                || (!stage && inspect(&path, files, false).is_err())
            {
                continue;
            }
            let Ok(entries) = path.read_dir() else {
                continue;
            };
            if entries.into_iter().all(|entry| {
                entry.is_ok_and(|e| {
                    e.file_type().is_ok_and(|t| t.is_file())
                        && e.file_name()
                            .to_str()
                            .is_some_and(|n| matches!(n, "lease" | "retired") || files.contains(&n))
                })
            }) {
                prune(&path);
            }
        }
    }

    fn current(&self) -> Option<&Build> {
        self.trial.as_ref().or(self.stable.as_ref())
    }

    fn read(root: &Path) -> Result<Self> {
        let path = root.join("state.json");
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            meta => ensure!(
                meta?.is_file() && root.symlink_metadata()?.is_dir(),
                "invalid state"
            ),
        }
        let file = File::open(path)?.take(8192);
        let state: Self = serde_json::from_reader(io::BufReader::new(file))?;
        if let (Some(a), Some(b)) = (&state.trial, &state.stable) {
            ensure!(a.id != b.id, "invalid install state");
        }
        Ok(state)
    }

    fn save(&self, root: &Path, old: Option<Build>) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        stage_atomically(&root.join("state.json"), &bytes, Some(0o600))?.commit()?;
        if let Some(dir) = old.map(|b| b.dir(root))
            && dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            let _ = File::create_new(dir.join("retired"));
            prune(&dir);
        }
        Ok(())
    }
}

pub struct Installation {
    root: PathBuf,
    state: State,
    newer: bool,
    running: Running,
    files: Files,
    _lock: Option<LockedFile>,
}

impl Installation {
    pub fn path(&self) -> &Path {
        self.running.path()
    }

    pub fn confirm(mut self) -> Result<Running> {
        if let Some(trial) = self.state.trial.take() {
            let old = self.state.stable.replace(trial);
            self.state.save(&self.root, old)?;
        }
        Ok(self.running)
    }

    pub fn rollback(mut self, reason: &str) -> Result<(Option<Running>, String)> {
        if self.newer {
            return Ok((None, "Update Fuigo to use this newer driver.".into()));
        }
        let trial = self.state.trial.take().context("no pending update")?;
        let Some(old) = &self.state.stable else {
            self.state.save(&self.root, Some(trial))?;
            return Ok((None, format!("Installation failed: {reason}")));
        };
        let dir = old.dir(&self.root);
        ensure!(
            old.valid(&dir, self.files, true),
            "previous installation damaged"
        );
        let running = Running::open(dir.join(self.files[0]), &old.version)?;
        self.state.save(&self.root, Some(trial))?;
        Ok((Some(running), format!("Restored {}: {reason}", old.version)))
    }
}

// Launch passes only a path, and another process may replace state.json during discovery.
fn leased_versions() -> MutexGuard<'static, Vec<(PathBuf, String)>> {
    static VERSIONS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    VERSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn browser_version_matches(driver: &Path, version: &str) -> bool {
    !version.is_empty()
        && leased_versions()
            .iter()
            .find(|(path, _)| path == driver)
            .map_or(BROWSER_VERSION, |(_, expected)| expected.as_str())
            == version
}

/// Keep this handle for the task so another process can safely confirm an update.
pub struct Running {
    path: PathBuf,
    lease: Option<File>,
}

impl Running {
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open(path: PathBuf, version: &str) -> Result<Self> {
        let file = File::open(path.with_file_name("lease"))?;
        file.try_lock_shared()?;
        leased_versions().push((path.clone(), version.into()));
        Ok(Self {
            path,
            lease: Some(file),
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut versions = leased_versions();
        if let Some(i) = versions.iter().position(|(path, _)| path == &self.path) {
            versions.swap_remove(i);
        }
        drop(versions);
        if let Some(lease) = self.lease.take() {
            // A program being started right now briefly shares the open file; closing ours alone would keep the lease.
            let _ = lease.unlock();
        }
        if let Some(dir) = self.path.parent()
            && dir.join("retired").is_file()
        {
            prune(dir);
        }
    }
}

fn prune(dir: &Path) {
    if let Ok(file) = File::open(dir.join("lease"))
        && file.try_lock().is_ok()
    {
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use fuigo_bundle::test_helpers::make_test_archive;

    use super::*;

    fn data(body: impl Read + Unpin) -> impl FnOnce(&mut File, u64) -> Result<u64> {
        move |file, limit| {
            futures::executor::block_on(copy_download(AllowStdIo::new(body), file, limit))
        }
    }

    fn fixture(url: &str, body: &[u8]) -> Release {
        Release {
            version: "1",
            url: url.into(),
            pin: Some((body.len() as u64, digest(body).unwrap())),
            files: &["tool"],
        }
    }

    #[test]
    fn only_pinned_assets_are_available() {
        assert_eq!(browser().version, "0.45.1");
        for release in [desktop(), browser()] {
            // Every platform with a published file has a pinned size and SHA-256.
            if let Some((size, sha256)) = &release.pin {
                assert!(*size > 0 && *size < 64 << 20);
                assert!(sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            } else {
                assert_eq!(release.status().unwrap(), Status::Unavailable);
                assert!(release.fetch().is_err());
            }
        }
        if matches!(OS, "macos" | "linux" | "windows") && ARCH == "x86_64" {
            assert!(desktop().pin.is_some() && browser().pin.is_some());
        }
        assert!(desktop_env().contains(&("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0".into())));
        assert!(desktop_env().contains(&("CUA_DRIVER_RS_UPDATE_CHECK", "false".into())));
        assert!(browser_env().contains(&("AGENT_BROWSER_FLOW_AUTO", "0")));
        assert!(browser_env().contains(&("AGENT_BROWSER_NO_VERSION_CHECK", "1")));
    }

    #[test]
    fn size_and_digest_fail_before_extraction() {
        let home = tempfile::tempdir().unwrap();
        let body = make_test_archive(&[("tool", b"new")]);
        let mut release = fixture("tool.tar.gz", &body);
        for size in [body.len() / 2, body.len() + 1, body.len()] {
            let hash = if size == body.len() {
                digest(io::empty()).unwrap()
            } else {
                digest(&body[..]).unwrap()
            };
            release.pin = Some((size as u64, hash));
            let mut reader = Cursor::new(&body);
            assert!(release.unpack(home.path(), data(&mut reader)).is_err());
            assert!(!home.path().join("tool").exists());
            assert!(reader.position() <= size as u64 + 1);
        }
    }

    #[test]
    fn a_folder_named_like_the_archive_is_accepted() {
        let home = tempfile::tempdir().unwrap();
        for (name, ok) in [("pack-1/tool", true), ("other/tool", false)] {
            let stage = tempfile::tempdir_in(home.path()).unwrap();
            let body = make_test_archive(&[(name, b"data")]);
            let mut release = fixture("tool.tar.gz", &body);
            release.url = "https://example.test/x/pack-1.tar.gz".into();
            let done = release.unpack(stage.path(), data(&body[..])).is_ok();
            assert_eq!(
                (done, stage.path().join("tool").exists()),
                (ok, ok),
                "{name}"
            );

            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            io::Write::write_all(&mut zip, b"data").unwrap();
            let body = zip.finish().unwrap().into_inner();
            let stage = tempfile::tempdir_in(home.path()).unwrap();
            let mut release = fixture("tool.zip", &body);
            release.url = "https://example.test/x/pack-1.zip".into();
            let done = release.unpack(stage.path(), data(&body[..])).is_ok();
            assert_eq!(
                (done, stage.path().join("tool").exists()),
                (ok, ok),
                "{name}"
            );
        }
    }

    #[test]
    fn tar_selects_only_the_regular_executable() {
        let home = tempfile::tempdir().unwrap();
        let body = make_test_archive(&[("tool", b"data"), ("library", b"ignored")]);
        let release = fixture("tool.tar.gz", &body);
        release.unpack(home.path(), data(&body[..])).unwrap();
        assert_eq!(fs::read(home.path().join("tool")).unwrap(), b"data");
        assert!(!home.path().join("library").exists());

        for (name, kind) in [
            ("../tool", tar::EntryType::Regular),
            ("/tool", tar::EntryType::Regular),
            ("tool", tar::EntryType::Symlink),
            ("tool", tar::EntryType::Link),
        ] {
            let stage = tempfile::tempdir_in(home.path()).unwrap();
            let gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
            let mut tar = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_link_name("../tool").unwrap();
            header.set_size(1);
            header.set_cksum();
            tar.append(&header, &b"x"[..]).unwrap();
            let body = tar.into_inner().unwrap().finish().unwrap();
            let release = fixture("tool.tar.gz", &body);
            assert!(release.unpack(stage.path(), data(&body[..])).is_err());
            assert!(!stage.path().join("tool").exists());
            assert_eq!(fs::read(home.path().join("tool")).unwrap(), b"data");
        }
    }

    #[test]
    fn windows_zip_requires_both_executables() {
        for complete in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let files: Files = &["cua-driver.exe", "cua-driver-uia.exe"];
            for name in files.iter().take(if complete { 2 } else { 1 }) {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(b"data").unwrap();
            }
            let body = zip.finish().unwrap().into_inner();
            let release = Release {
                files,
                ..fixture("driver.zip", &body)
            };
            assert_eq!(
                release.unpack(home.path(), data(&body[..])).is_ok(),
                complete
            );
        }
    }

    #[test]
    fn concurrent_launches_lease_the_installed_driver_through_discovery() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = fixture("tool", b"old");
        let initial = release.prepare(root.into(), data(&b"old"[..])).unwrap();
        drop(initial.confirm().unwrap());
        let first = release.for_launch(root.into(), data(io::empty())).unwrap();
        let second = release.for_launch(root.into(), data(io::empty())).unwrap();
        let next = fixture("tool", b"new");
        let update = next.prepare(root.into(), data(&b"new"[..])).unwrap();
        drop(update.confirm().unwrap());
        let path = first.path().to_owned();
        drop(second.confirm().unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(first.confirm().unwrap());
        assert!(!path.exists());
        assert_eq!(next.status_in(root).unwrap(), Status::Current);
    }

    #[test]
    fn offline_launch_keeps_the_verified_driver_and_retries_the_update_later() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let old = fixture("tool", b"old");
        let new = Release {
            version: "2",
            ..fixture("tool", b"new")
        };
        let initial = old.prepare(root.into(), data(&b"old"[..])).unwrap();
        drop(initial.confirm().unwrap());
        let wait_for_update = || {
            let options =
                LockOptions::new().with_poll(Duration::from_secs(5), Duration::from_millis(10));
            drop(lock_file(&root.join("install.lock"), &options).unwrap());
        };
        let (resume, paused) = std::sync::mpsc::channel();
        let launch = new
            .for_launch(root.into(), move |_, _| {
                paused.recv_timeout(Duration::from_secs(5)).unwrap();
                anyhow::bail!("offline")
            })
            .unwrap();
        let active = launch.confirm().unwrap();
        assert_eq!(fs::read(active.path()).unwrap(), b"old");
        let concurrent = new.for_launch(root.into(), data(io::empty())).unwrap();
        assert_eq!(concurrent.path(), active.path());
        resume.send(()).unwrap();
        wait_for_update();
        assert_eq!(new.status_in(root).unwrap(), Status::Outdated);
        let retry = new.for_launch(root.into(), data(&b"new"[..])).unwrap();
        assert_eq!(retry.path(), active.path());
        wait_for_update();
        let trial = new.for_launch(root.into(), data(io::empty())).unwrap();
        let updated = trial.confirm().unwrap();
        assert_eq!(fs::read(updated.path()).unwrap(), b"new");
        assert_eq!(fs::read(active.path()).unwrap(), b"old");
        fs::write(updated.path(), b"bad").unwrap();
        assert!(old.for_launch(root.into(), data(io::empty())).is_err());
    }

    #[test]
    fn a_dropped_trial_can_be_rolled_back_and_an_active_task_keeps_its_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let old = fixture("tool", b"old");
        let new = Release {
            version: "2",
            ..fixture("tool", b"new")
        };
        assert_eq!(old.status_in(root).unwrap(), Status::Missing);
        let first = old.prepare(root.into(), data(&b"old"[..])).unwrap();
        let previous = first.confirm().unwrap();
        let path = previous.path().to_owned();
        assert_eq!(new.status_in(root).unwrap(), Status::Outdated);
        assert!(new.prepare(root.into(), data(&b"bad"[..])).is_err());
        assert_eq!(old.status_in(root).unwrap(), Status::Current);

        let trial = new.prepare(root.into(), data(&b"new"[..])).unwrap();
        let candidate = trial.path().to_owned();
        let busy = new.prepare(root.into(), data(io::empty())).err().unwrap();
        assert!(busy.to_string().contains("in progress"));
        let lock_error = busy.downcast_ref::<fuigo_file_lock::LockError>().unwrap();
        assert!(lock_error.is_busy());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(trial);
        let resumed = new.prepare(root.into(), data(io::empty())).unwrap();
        assert_eq!(resumed.path(), candidate);
        let (restored, message) = resumed.rollback("startup failed").unwrap();
        assert!(message.contains("startup failed"));
        assert_eq!(restored.unwrap().path(), path);
        assert!(!candidate.exists());
        assert_eq!(old.status_in(root).unwrap(), Status::Current);

        let trial = new.prepare(root.into(), data(&b"new"[..])).unwrap();
        let active = trial.confirm().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(previous);
        assert!(!path.exists());
        assert_eq!(fs::read(active.path()).unwrap(), b"new");
        fs::write(active.path(), b"damaged").unwrap();
        assert_eq!(new.status_in(root).unwrap(), Status::Outdated);
    }

    #[test]
    fn a_replaced_executable_cannot_pass_launch_verification() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = fixture("tool", b"new");
        let active = release.prepare(root.into(), data(&b"new"[..])).unwrap();
        let path = active.path().to_owned();
        drop(active.confirm().unwrap());
        let modified = path.metadata().unwrap().modified().unwrap();
        fs::write(&path, b"bad").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(release.prepare(root.into(), data(io::empty())).is_err());
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            assert_eq!(release.status_in(root).unwrap(), Status::Missing);
            std::os::unix::fs::symlink("lease", &path).unwrap();
            assert_eq!(release.status_in(root).unwrap(), Status::Outdated);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_accepts_the_restored_version_only_for_its_lease() {
        async fn start(driver: &Path) -> Result<crate::web::Web> {
            crate::web::Web::start(
                driver,
                &driver.with_file_name("browser"),
                serde_json::json!({"type":"string"}),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
        }

        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let body = include_str!("web/fixture.py").replace("0.45.1", "0.44.0");
        let old = Release {
            version: "0.44.0",
            ..fixture("tool", body.as_bytes())
        };
        let new = Release {
            version: BROWSER_VERSION,
            ..fixture("tool", body.as_bytes())
        };
        let first = old.prepare(root.into(), data(body.as_bytes())).unwrap();
        drop(first.confirm().unwrap());
        let trial = new.prepare(root.into(), data(body.as_bytes())).unwrap();
        assert!(start(trial.path()).await.is_err());
        let restored = trial.rollback("startup failed").unwrap().0.unwrap();
        let path = restored.path().to_owned();
        start(&path).await.unwrap().close().await.unwrap();
        drop(restored);
        assert!(!browser_version_matches(&path, "0.44.0"));
    }

    #[test]
    fn older_launch_keeps_the_newer_driver() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let mut old = fixture("tool", b"old");
        old.version = "1.9.0";
        let mut new = fixture("tool", b"new");
        new.version = "1.10.0";
        let installed = new
            .prepare(root.into(), data(&b"new"[..]))
            .unwrap()
            .confirm()
            .unwrap();
        let launch = old.for_launch(root.into(), data(&b"old"[..])).unwrap();
        let options =
            LockOptions::new().with_poll(Duration::from_secs(5), Duration::from_millis(10));
        drop(lock_file(&root.join("install.lock"), &options).unwrap());
        assert_eq!(launch.path(), installed.path());
        let (fallback, notice) = launch.rollback("startup failed").unwrap();
        assert!(fallback.is_none());
        assert!(notice.contains("Update Fuigo"));
        assert_eq!(old.status_in(root).unwrap(), Status::Current);
        assert!(State::read(root).unwrap().trial.is_none());
        assert!(old.prepare(root.into(), data(&b"old"[..])).is_err());
    }

    #[test]
    fn startup_prunes_abandoned_stages_and_only_unleased_builds() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let old = fixture("tool", b"old");
        let new = fixture("tool", b"new");
        let driver = old
            .prepare(root.into(), data(&b"old"[..]))
            .unwrap()
            .confirm()
            .unwrap();
        let path = driver.path().to_owned();
        let lease = File::open(path.with_file_name("lease")).unwrap();
        lease.try_lock_shared().unwrap();
        let current = new
            .prepare(root.into(), data(&b"new"[..]))
            .unwrap()
            .confirm()
            .unwrap();
        drop(driver);
        let stage = tempfile::Builder::new()
            .prefix("stage-")
            .rand_bytes(10)
            .tempdir_in(root)
            .unwrap()
            .keep();
        File::create_new(stage.join("lease")).unwrap();
        fs::write(stage.join("tool"), b"partial").unwrap();
        let other = root.join(Uuid::new_v4().to_string());
        fs::create_dir(&other).unwrap();
        fs::write(other.join("notes"), b"keep").unwrap();
        new.status_in(root).unwrap();
        assert!(path.exists());
        assert!(!stage.exists());
        // Another test's starting program may briefly share the open file.
        lease.unlock().unwrap();
        new.status_in(root).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read(current.path()).unwrap(), b"new");
        assert_eq!(fs::read(other.join("notes")).unwrap(), b"keep");
    }

    #[cfg(windows)]
    #[test]
    fn a_scan_blocking_the_driver_folder_rename_gives_retry_advice() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = fixture("tool", b"new");
        let mut scan = None;
        let result = release.prepare(root.into(), |file, limit| {
            let stage = fs::read_dir(root)?
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().starts_with("stage-"))
                .unwrap();
            scan = Some(
                File::options()
                    .read(true)
                    .share_mode(3)
                    .open(stage.path().join("lease"))?,
            );
            data(&b"new"[..])(file, limit)
        });
        drop(scan);
        assert_eq!(result.err().unwrap().to_string(), SCANNING);
    }

    #[cfg(windows)]
    #[test]
    fn a_brief_sharing_violation_retries_but_access_denied_does_not() {
        let mut scan = true;
        retry_sharing(false, || {
            if std::mem::take(&mut scan) {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(())
            }
        })
        .unwrap();
        let held = anyhow::Error::new(io::Error::from_raw_os_error(32)).context("could not start");
        assert!(launch_error(&held).contains("virus scan"));
        let mut denied = true;
        let error = retry_sharing(false, || {
            if std::mem::take(&mut denied) {
                Err(io::Error::from_raw_os_error(5))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn a_stalled_first_download_does_not_block_or_replace_a_retry() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = fixture("tool", b"new");
        let mut retried = None;
        let late = release.prepare(root.into(), |file, limit| {
            release.status_in(root)?;
            retried = Some(release.prepare(root.into(), data(&b"new"[..]))?.confirm()?);
            data(&b"new"[..])(file, limit)
        });
        assert!(late.is_err());
        let installed = retried.unwrap();
        assert_eq!(
            State::read(root).unwrap().stable.unwrap().dir(root),
            installed.path().parent().unwrap()
        );
    }

    #[tokio::test]
    async fn stop_closes_a_stalled_driver_download() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::time::timeout;

        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("driver");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/tool", listener.local_addr().unwrap());
        let release = fixture(&url, b"new");
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let worker = tokio::task::spawn_blocking(move || release.fetch_in(root, cancel));
        timeout(Duration::from_secs(5), async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
            }
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nn")
                .await
                .unwrap();
            stop.cancel();
            assert!(worker.await.unwrap().is_err());
            match socket.read(&mut [0]).await {
                Ok(0) => (),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
                other => panic!("Expected a closed download, got {other:?}"),
            }
        })
        .await
        .unwrap();
        let state = State::read(&home.path().join("driver")).unwrap();
        assert!(state.current().is_none());
    }

    #[test]
    fn a_dropped_first_download_does_not_publish_a_trial() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = fixture("tool", b"new");
        drop(release.prepare(root.into(), data(&b"new"[..])).unwrap());
        assert_eq!(release.status_in(root).unwrap(), Status::Missing);
    }

    #[test]
    fn download_failure_gives_safe_retry_advice() {
        let home = tempfile::tempdir().unwrap();
        let error = fixture("tool", b"new")
            .prepare(home.path().into(), |_, _| {
                anyhow::bail!("private network detail")
            })
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("proxy") && error.contains("try again"));
        assert!(!error.contains("private network detail"));
    }

    #[test]
    fn failed_first_launch_restores_missing() {
        let home = tempfile::tempdir().unwrap();
        let release = fixture("tool", b"new");
        let trial = release
            .prepare(home.path().into(), data(&b"new"[..]))
            .unwrap();
        assert!(trial.rollback("failed").unwrap().0.is_none());
        assert_eq!(release.status_in(home.path()).unwrap(), Status::Missing);
    }
}
