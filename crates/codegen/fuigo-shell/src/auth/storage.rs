use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fuigo_secrets::in_place::{read as read_in_place, rewrite as rewrite_in_place};

use super::model::{API_KEY_SCOPE, AuthMode, AuthStore, FuigoAuth};

#[must_use]
pub(crate) struct AuthFileLock {
    pub(super) heartbeat: Option<super::manager::lock::LockHeartbeat>,
    pub(super) file: File,
}

impl Drop for AuthFileLock {
    fn drop(&mut self) {
        // Join the heartbeat while the flock is held; a late rewrite would stamp a sibling's lock.
        self.heartbeat.take();
    }
}

impl AuthFileLock {
    // TODO: delete once the token endpoint tolerates racing refreshes; this guards the rule that a refresh token can be used only once
    /// False if the lock file was replaced out from under us.
    #[cfg(unix)]
    pub(crate) fn still_live(&self, auth_json_path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let lock_path = auth_json_path.with_file_name(super::manager::lock::LOCK_FILE_NAME);
        let (Ok(fd_meta), Ok(path_meta)) = (self.file.metadata(), std::fs::metadata(&lock_path))
        else {
            return false;
        };
        fd_meta.ino() == path_meta.ino() && fd_meta.dev() == path_meta.dev()
    }

    /// Non-Unix has no inode identity, so revalidation is deliberately a no-op.
    #[cfg(not(unix))]
    pub(crate) fn still_live(&self, _auth_json_path: &Path) -> bool {
        true
    }
}

/// The login store path: `$FUIGO_AUTH_PATH` when set, else `<fuigo_home>/auth.json`.
/// The single resolver shared by [`super::AuthManager`] and the managed-config identity reads: a reader that bypasses it
/// splits "who is signed in" between the two (P167: a login at a custom path made startup delete the org's policy).
/// Exactly the auth manager's long-standing rule (`std::env::var`): a set value is used as given, even empty; an unset
/// or non-UTF-8 value falls back to the default.
pub fn auth_json_path(fuigo_home: &Path) -> PathBuf {
    resolve_auth_json_path(std::env::var("FUIGO_AUTH_PATH").ok(), fuigo_home)
}

fn resolve_auth_json_path(fuigo_auth_path: Option<String>, fuigo_home: &Path) -> PathBuf {
    fuigo_auth_path
        .map(PathBuf::from)
        .unwrap_or_else(|| fuigo_home.join("auth.json"))
}

pub fn read_auth_json(auth_file: &Path) -> std::io::Result<AuthStore> {
    read_auth_json_with(auth_file, true)
}

/// [`read_auth_json`] for a caller that takes the store's contents as proof of a sign-out: a blank file (a crash or
/// disk-full artifact; every sign-out writes at least `{}`) is an `InvalidData` error here, never an empty store.
pub(crate) fn read_auth_json_strict(auth_file: &Path) -> std::io::Result<AuthStore> {
    read_auth_json_with(auth_file, false)
}

fn read_auth_json_with(auth_file: &Path, blank_is_empty: bool) -> std::io::Result<AuthStore> {
    let contents = read_in_place(auth_file)?;

    // Tighten world-readable copies (hand-restored, umask edge cases, etc.).
    // Best-effort: a chmod failure must not block login/read paths.
    if let Err(e) = crate::util::secure_file::ensure_owner_only_permissions(auth_file) {
        tracing::warn!(
            path = %auth_file.display(),
            error = %e,
            "auth: failed to enforce owner-only permissions on auth.json"
        );
    }

    // Empty files are valid (recover from prior crash/partial write).
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        if !blank_is_empty {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "auth.json is blank",
            ));
        }
        return Ok(AuthStore::new());
    }

    let map = serde_json::from_str(trimmed)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(map)
}

/// Read auth.json, returning an empty map if the file does not exist.
///
/// Non-empty corrupt JSON, permission errors, etc. are returned as errors.
/// The caller can then decide whether to skip the write (to avoid clobbering sibling scopes).
///
pub(crate) fn read_auth_json_or_empty(auth_file: &Path) -> std::io::Result<AuthStore> {
    match read_auth_json(auth_file) {
        Ok(map) => Ok(map),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AuthStore::new()),
        Err(e) => Err(e),
    }
}

/// Best-effort backup of a corrupt (unparseable) auth.json.
///
/// If the file exists and `read_auth_json` fails with `InvalidData`, it is renamed to `auth.json.corrupt.<millis>` in the same directory.
/// Returns the backup path. This runs before recovery writes so the original bytes are never silently lost.
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub(crate) fn backup_corrupt_auth_file(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    if read_auth_json(path).is_ok() {
        return None;
    }

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "auth.json".to_string());

    let backup_name = format!("{}.corrupt.{}", file_name, ts);
    let backup = path.with_file_name(backup_name);

    match std::fs::rename(path, &backup) {
        Ok(()) => {
            // Corrupt backups still hold token material, so keep them owner-only
            let _ = crate::util::secure_file::ensure_owner_only_permissions(&backup);
            tracing::warn!(
                original = %path.display(),
                backup = %backup.display(),
                "auth: backed up corrupt auth.json before recovery write"
            );
            // Must reach unified.jsonl: the tracing line above is invisible in production captures
            // This is the only record of both the corruption and where the original bytes went
            fuigo_telemetry::unified_log::error(
                "auth: corrupt auth.json backed up",
                None,
                Some(serde_json::json!({
                    "original": path.display().to_string(),
                    "backup": backup.display().to_string(),
                })),
            );
            Some(backup)
        }
        Err(e) => {
            tracing::warn!(error = %e, "auth: failed to rename corrupt auth.json for backup");
            fuigo_telemetry::unified_log::error(
                "auth: corrupt auth.json backup failed",
                None,
                Some(serde_json::json!({
                    "original": path.display().to_string(),
                    "error": e.to_string(),
                })),
            );
            None
        }
    }
}

/// Read auth.json for an upcoming write, with recovery for corrupt files.
///
/// - Missing or empty: returns an empty map (safe to write fresh)
/// - Valid JSON: returns the parsed map
/// - Non-empty corrupt JSON: backs up to `auth.json.corrupt.<millis>`, then returns an empty map so the caller can write the new credential.
///
/// Other I/O errors (PermissionDenied, etc.) are still returned as errors.
pub(crate) fn read_auth_json_or_empty_recovering_corrupt(
    auth_file: &Path,
) -> std::io::Result<AuthStore> {
    match read_auth_json(auth_file) {
        Ok(map) => Ok(map),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AuthStore::new()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            let _ = backup_corrupt_auth_file(auth_file);
            Ok(AuthStore::new())
        }
        Err(e) => Err(e),
    }
}

/// Persist `auth.json` atomically (a temp file, then a rename), so every reader, older versions included, finds a whole
/// JSON store at all times.
///
/// Three cases rewrite the store in place instead ([`write_auth_json_in_place`]):
/// - A strict or minimal session pins the store (Linux, `fuigo_secrets::in_place::pin`): its grant is bound to the file's
///   inode. Once another window (an older version, which knows no pin) has renamed a new store over it, the session can
///   still read the store but not write it, and keeps its own renewals in memory.
/// - The rename is refused and a regular store exists: such a session itself, whose sandbox grants no file beside it.
/// - The disk is full: the in-place write reuses the old content's blocks.
///
/// Writers are serialised by `auth.json.lock`. A kill during an in-place rewrite leaves the old or the new store for this
/// version's readers (`fuigo_secrets::in_place`); a failed one restores the prior content best-effort. Invalid JSON (a
/// kill while the disk is full, a hand edit) is moved aside to `auth.json.corrupt.*` by the next locked writer
/// ([`read_auth_json_or_empty_recovering_corrupt`]).
pub(super) fn write_auth_json(auth_file: &Path, auth_store: &AuthStore) -> std::io::Result<()> {
    write_auth_json_with(auth_file, auth_store, write_auth_json_atomic)
}

/// Dispatch helper: rewrite a pinned regular store in place; else run `atomic`, and on `PermissionDenied` with an existing regular store, and on `StorageFull`, fall back to
/// an in-place write. Split out (with `atomic` injectable) so the fallbacks are unit-testable.
fn write_auth_json_with(
    auth_file: &Path,
    auth_store: &AuthStore,
    atomic: fn(&Path, &AuthStore) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Some(launch) = super::launch_credential()
        && auth_store.values().any(|auth| {
            launch.contains(&auth.key)
                || auth
                    .refresh_token
                    .as_deref()
                    .is_some_and(|token| launch.contains(token))
        })
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Launch credentials cannot be saved.",
        ));
    }
    #[cfg(test)]
    if WRITE_FAULT_PATHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|p| p == auth_file)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "injected write fault (WRITE_FAULT_PATHS)",
        ));
    }
    // lstat: a symlinked store is never granted by a sandbox, and is not written through
    let regular = auth_file
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file());
    // Held across the rename: a session starting meanwhile waits for the new store
    let unpinned = fuigo_secrets::in_place::unpinned(auth_file);
    if regular && unpinned.is_none() && write_auth_json_in_place(auth_file, auth_store).is_ok() {
        return Ok(());
    }
    match atomic(auth_file, auth_store) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && regular => {
            write_auth_json_in_place(auth_file, auth_store).inspect_err(|e| {
                // On record, or a renewal kept only in memory has no cause
                fuigo_telemetry::unified_log::warn(
                    "auth: in-place write of auth.json failed; the renewed login is kept in memory only",
                    None,
                    Some(serde_json::json!({
                        "path": auth_file.display().to_string(),
                        "error": e.kind().to_string(),
                    })),
                );
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            tracing::warn!(
                path = %auth_file.display(),
                "auth: disk full during atomic write, falling back to in-place write"
            );
            // Must reach unified.jsonl: a silent in-memory-only credential (the prior behavior) leaves sibling processes with a stale refresh token
            // Without the log there is no record of why
            fuigo_telemetry::unified_log::warn(
                "auth: disk full, falling back to non-atomic in-place write",
                None,
                Some(serde_json::json!({
                    "path": auth_file.display().to_string(),
                })),
            );
            write_auth_json_in_place(auth_file, auth_store)
        }
        other => other,
    }
}

/// The in-place write: `auth_store` serialized over `path`, keeping its inode (`fuigo_secrets::in_place::rewrite`),
/// owner-only (0o600) and `fsync`'d.
fn write_store_to(path: &Path, auth_store: &AuthStore) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(auth_store)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    rewrite_in_place(path, &json)?;
    // Best-effort after durable content, as in `write_store_impl`; the load path re-tightens on the next read
    if let Err(e) = crate::util::secure_file::ensure_owner_only_permissions(path) {
        tracing::warn!(
            error = %e,
            path = %path.display(),
            "auth: failed to ensure owner-only permissions after write"
        );
    }
    Ok(())
}

/// Serialize `auth_store` to a temp file that must not exist yet: created exclusively and without following a symlink
/// (audit S1-F7), and a failed owner-only tighten is an error, so the caller discards the file instead of publishing
/// token bytes that other accounts may read.
fn write_store_to_new(path: &Path, auth_store: &AuthStore) -> std::io::Result<()> {
    write_store_impl(path, auth_store, true)
}

#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
fn write_store_impl(path: &Path, auth_store: &AuthStore, fresh: bool) -> std::io::Result<()> {
    use crate::util::secure_file::{open_secure_file, open_secure_file_new};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = if fresh {
        open_secure_file_new(path)?
    } else {
        open_secure_file(path)?
    };
    // Windows: the ACL goes on the empty file, before any token byte is written.
    #[cfg(windows)]
    if fresh {
        crate::util::secure_file::ensure_owner_only_permissions(path)?;
    }
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, auth_store)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| e.into_error())?
        .sync_all()?;
    // `open_secure_file` mode bits apply only on create; tighten existing paths.
    // Best-effort after durable content: a chmod-only failure must not look like a failed write
    // The in-place fallback restores the prior snapshot on any `write_store_to` Err, which would discard freshly written tokens
    // The load path re-tightens on the next read
    if let Err(e) = crate::util::secure_file::ensure_owner_only_permissions(path) {
        if fresh {
            return Err(e);
        }
        tracing::warn!(
            error = %e,
            path = %path.display(),
            "auth: failed to ensure owner-only permissions after write"
        );
    }
    Ok(())
}

/// Test-only, path-scoped write faults: `write_auth_json` fails with `Unsupported` for exactly the `auth.json`
/// paths listed here. A list, each test adding and removing only its own path, so parallel tests in the same process
/// neither sabotage nor clear each other's fault.
#[cfg(test)]
pub(super) static WRITE_FAULT_PATHS: std::sync::Mutex<Vec<PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Test-only: fail every write of `auth_file` until the guard drops.
#[cfg(test)]
#[must_use]
pub(super) fn inject_write_fault(auth_file: &Path) -> impl Drop + use<> {
    struct Clear(PathBuf);
    impl Drop for Clear {
        fn drop(&mut self) {
            WRITE_FAULT_PATHS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|p| *p != self.0);
        }
    }
    WRITE_FAULT_PATHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(auth_file.to_owned());
    Clear(auth_file.to_owned())
}

/// Atomic write: a temp file, then a rename.
/// Unix `rename(2)` replaces atomically; Windows `rename` requires removing the target first.
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
fn write_auth_json_atomic(auth_file: &Path, auth_store: &AuthStore) -> std::io::Result<()> {
    // Unique per write (pid and a monotonic seq): two concurrent in-process writers must not share one tmp path
    // The background mint and the proactive refresher can both write at once
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    // The random suffix makes the name unpredictable; the file is also created exclusively (`write_store_to_new`)
    let tmp = auth_file.with_extension(format!(
        "json.{}.{}.{:016x}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        rand::random::<u64>()
    ));

    // Reclaim the temp file on any early return (write/sync/rename failure); the unique name otherwise accumulates one orphan per failed write
    struct TmpReclaim<'a>(Option<&'a Path>);
    impl Drop for TmpReclaim<'_> {
        #[allow(
            clippy::disallowed_methods,
            reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
        )]
        fn drop(&mut self) {
            if let Some(p) = self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let mut tmp_reclaim = TmpReclaim(Some(&tmp));

    write_store_to_new(&tmp, auth_store)?;
    // `std::fs::rename` replaces an existing file on every platform: never delete `auth_file` first (audit S1-F8), or a
    // crash between the two calls leaves no login. If Windows refuses the replace (a reader holds the file open without
    // delete sharing), fall back to the in-place writer, which keeps the old bytes until it rewrites them.
    let renamed = std::fs::rename(&tmp, auth_file);
    #[cfg(windows)]
    if renamed.is_err() {
        return write_auth_json_in_place(auth_file, auth_store);
    }
    renamed?;
    tmp_reclaim.0 = None; // renamed into place; nothing to reclaim
    // Re-assert on the final path (covers rename edge cases and FS quirks)
    // Best-effort: rename already published the new tokens.
    if let Err(e) = crate::util::secure_file::ensure_owner_only_permissions(auth_file) {
        tracing::warn!(
            error = %e,
            path = %auth_file.display(),
            "auth: failed to ensure owner-only permissions after rename"
        );
    }
    Ok(())
}

/// Rewrite `auth.json` in place (`fuigo_secrets::in_place::rewrite`: crash-safe, never blank, same inode).
///
/// Runs only where [`write_auth_json`] says the store cannot be renamed over. On a full disk the overwrite reuses the old
/// content's blocks.
///
/// The prior content is snapshotted first and restored best-effort if the rewrite fails partway.
/// A failed fallback must not leave an empty or torn file where a parseable (if stale) credential used to be.
/// A partial file that survives (because even the restore failed) is healed on the next read via [`read_auth_json_or_empty_recovering_corrupt`].
fn write_auth_json_in_place(auth_file: &Path, auth_store: &AuthStore) -> std::io::Result<()> {
    write_auth_json_in_place_with(auth_file, auth_store, write_store_to)
}

/// Inner of [`write_auth_json_in_place`] with `write` injectable so the rollback-on-failure path is unit-testable without an actually-full disk.
fn write_auth_json_in_place_with(
    auth_file: &Path,
    auth_store: &AuthStore,
    write: fn(&Path, &AuthStore) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Snapshot the prior bytes so a torn/empty write can be rolled back to the previous on-disk credential
    // `prior` is `None` when the file is absent
    let prior = read_in_place(auth_file).ok();
    match write(auth_file, auth_store) {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Some(prior) = prior
                && let Err(restore_err) = restore_prior_bytes(auth_file, prior.as_bytes())
            {
                tracing::warn!(
                    error = %restore_err,
                    "auth: failed to restore prior auth.json after in-place write failure"
                );
            }
            Err(e)
        }
    }
}

/// Best-effort rollback: rewrite `bytes` (owner-only, `fsync`'d) after a failed in-place write.
/// A torn or empty file must not replace the prior credential.
fn restore_prior_bytes(auth_file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    rewrite_in_place(auth_file, bytes)?;
    crate::util::secure_file::ensure_owner_only_permissions(auth_file)?;
    Ok(())
}

/// Read the API key from the `fuigo::api_key` scope in auth.json.
pub fn read_api_key(fuigo_home: &Path) -> Option<String> {
    let path = auth_json_path(fuigo_home);
    let map = read_auth_json(&path).ok()?;
    map.get(API_KEY_SCOPE).map(|a| a.key.clone())
}

/// Serializes, within this process, every read-modify-write of `auth.json` together with the in-memory credential
/// write that belongs to it: `AuthManager::update` / `save_without_enrichment`, the spawned `/user` enrichment merge,
/// scope removal and stale-scope pruning, the API-key writers below, and every write of an `AuthManager`'s in-memory
/// credential.
///
/// The `auth.json` file lock orders PROCESSES; every read-modify-write of the file takes it (see
/// `cross_process_race_tests`). This lock additionally pairs each disk write with its in-memory write, so an enrichment
/// merge cannot interleave with an `update` and restore the OLDER access and refresh tokens in memory or on disk
/// (measured under host load as `enrichment_task_preserves_interleaved_token_rotation` ending with `key-v1`/`rt-v1`).
/// A reverted refresh token is later spent twice and fails with `invalid_grant`.
///
/// One lock for the process, not one per path: a per-path key has to establish file identity (symlinks, case-folding
/// filesystems, a directory created mid-write), and any miss there reopens the race. The sections are short.
/// Reentrant, so a guarded section may call another guarded helper (`with_inner_write` inside `update`). Every
/// section is synchronous: never hold the guard across `.await` (it is `!Send`, so the compiler refuses most attempts).
/// Order: the `auth.json` file lock, when held, is taken first; then this; then `inner` / `permanent_failure`.
/// Nothing holding `inner` or `permanent_failure` takes this.
pub(crate) fn auth_state_lock() -> parking_lot::ReentrantMutexGuard<'static, ()> {
    auth_state().lock()
}

fn auth_state() -> &'static parking_lot::ReentrantMutex<()> {
    static AUTH_STATE: parking_lot::ReentrantMutex<()> = parking_lot::const_reentrant_mutex(());
    &AUTH_STATE
}

/// Store a plain API key in auth.json under the `fuigo::api_key` scope.
///
/// Uses the corrupt-recovery reader so a malformed auth.json (e.g. from a previous crash) can be healed when the user sets an API key.
///
/// A read-modify-write of the whole file, so it holds the cross-process `auth.json` lock from the read through the
/// write; otherwise a sibling's token rotation landing in between would be rolled back by this write. Waits at most
/// `AUTH_LOCK_TIMEOUT` and never writes unlocked: a lock it cannot get is an error.
/// Blocks the calling thread while it waits; async callers use [`store_api_key_async`].
pub fn store_api_key(fuigo_home: &Path, api_key: &str) -> std::io::Result<()> {
    store_api_key_from(fuigo_home, api_key, None)
}

/// [`store_api_key`] for a key the Flux browser sign-in minted: records that, so signing out can revoke it.
pub fn store_browser_api_key(fuigo_home: &Path, api_key: &str) -> std::io::Result<()> {
    store_api_key_from(
        fuigo_home,
        api_key,
        Some(super::flux_signin::CLIENT_ID.to_owned()),
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
fn store_api_key_from(
    fuigo_home: &Path,
    api_key: &str,
    minted_for: Option<String>,
) -> std::io::Result<()> {
    let path = auth_json_path(fuigo_home);
    std::fs::create_dir_all(fuigo_home)?;
    let flock =
        super::manager::lock::lock_auth_file_blocking(&path, super::manager::AUTH_LOCK_TIMEOUT)
            .into_io_result()?;
    store_api_key_locked(&path, api_key, minted_for, &flock)
}

/// [`store_api_key`] for async callers: waits for the cross-process lock without blocking a runtime thread.
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub(crate) async fn store_api_key_async(fuigo_home: &Path, api_key: &str) -> std::io::Result<()> {
    let path = auth_json_path(fuigo_home);
    std::fs::create_dir_all(fuigo_home)?;
    let flock = super::manager::lock::try_lock_auth_file_async(
        &path,
        super::manager::AUTH_LOCK_TIMEOUT,
        super::manager::lock::Heartbeat::Skip,
    )
    .await
    .into_io_result()?;
    store_api_key_locked(&path, api_key, None, &flock)
}

/// The read-modify-write itself; `_flock` proves the caller holds the cross-process lock.
fn store_api_key_locked(
    path: &Path,
    api_key: &str,
    minted_for: Option<String>,
    _flock: &AuthFileLock,
) -> std::io::Result<()> {
    let _state = auth_state_lock();
    let mut map = read_auth_json_or_empty_recovering_corrupt(path)?;
    // Saving the same key again (`fuigo/setApiKey` right after a browser sign-in) does not change where it came from.
    let minted_for = minted_for.or_else(|| {
        map.get(API_KEY_SCOPE)
            .filter(|auth| auth.key == api_key)
            .and_then(|auth| auth.oidc_client_id.clone())
    });
    map.insert(
        API_KEY_SCOPE.to_owned(),
        FuigoAuth {
            key: api_key.to_owned(),
            auth_mode: AuthMode::ApiKey,
            // This synchronous edit observes the exact API-key scope under the lock.
            login_generation: map
                .get(API_KEY_SCOPE)
                .and_then(|auth| auth.login_generation.clone()),
            // Only ever set on this scope for a browser-minted key; the token refreshers skip an entry with no refresh token.
            oidc_client_id: minted_for,
            ..Default::default()
        },
    );
    write_auth_json(path, &map)
}

/// Remove the `fuigo::api_key` scope from auth.json.
///
/// Same locking as [`store_api_key`]: the cross-process lock is held from the read through the write, bounded by
/// `AUTH_LOCK_TIMEOUT`, and never skipped. Nothing to clear when auth.json is absent. An emptied store is written as
/// `{}`, never deleted, so another process still sees a sign-out done earlier.
pub fn clear_api_key(fuigo_home: &Path) -> std::io::Result<()> {
    let path = auth_json_path(fuigo_home);
    if !path.exists() {
        return Ok(());
    }
    let flock =
        super::manager::lock::lock_auth_file_blocking(&path, super::manager::AUTH_LOCK_TIMEOUT)
            .into_io_result()?;
    clear_api_key_locked(&path, &flock)
}

/// [`clear_api_key`] for async callers, which read the key as `saved` before they waited. `Ok(false)`: another key
/// has been saved since, and it is kept.
pub(crate) async fn clear_api_key_async(
    fuigo_home: &Path,
    saved: Option<&str>,
) -> std::io::Result<bool> {
    let path = auth_json_path(fuigo_home);
    if !path.exists() {
        return Ok(true);
    }
    let flock = super::manager::lock::try_lock_auth_file_async(
        &path,
        super::manager::AUTH_LOCK_TIMEOUT,
        super::manager::lock::Heartbeat::Skip,
    )
    .await
    .into_io_result()?;
    if read_api_key(fuigo_home).is_some_and(|now| Some(now.as_str()) != saved) {
        return Ok(false);
    }
    clear_api_key_locked(&path, &flock)?;
    Ok(true)
}

#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
fn clear_api_key_locked(path: &Path, _flock: &AuthFileLock) -> std::io::Result<()> {
    let _state = auth_state_lock();
    // Only a missing file is "already cleared": an unreadable or unparsable store may still hold the key, and the
    // caller drops its in-memory copy only on `Ok`.
    // Strict: a blank file is never rewritten as `{}` (which other processes read as a sign-out).
    let mut map = match read_auth_json_strict(path) {
        Ok(map) => map,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // A blank file holds no key: clear it in memory too, write nothing.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData && read_auth_json(path).is_ok() => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    map.remove(API_KEY_SCOPE);
    // Written even when empty: a deleted file would read as a disk glitch and hide an earlier sign-out (R-96).
    write_auth_json(path, &map)
}

/// A temp file left by a crash is only removed by logout once it is older than this, so a write in flight in another
/// Fuigo process is never pulled out from under it.
const STALE_TMP_AGE: std::time::Duration = std::time::Duration::from_secs(600);

/// On logout: delete the credential copies next to `auth_file` that no other path removes (audit S1-F6): corrupt
/// backups (`<name>.corrupt.*`) and temp files a crash left behind (`<stem>.json.*.tmp`, older than
/// [`STALE_TMP_AGE`]). Best-effort: a failure is logged and never fails the logout.
#[allow(
    clippy::disallowed_methods,
    reason = "auth state under FUIGO_HOME (~/.fuigo/auth*); not inside a session folder"
)]
pub(crate) fn remove_credential_leftovers(auth_file: &Path) {
    let dir = auth_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (Some(name), Some(stem)) = (
        auth_file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned()),
        auth_file
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned()),
    ) else {
        return;
    };
    let corrupt_prefix = format!("{name}.corrupt.");
    let tmp_prefix = format!("{stem}.json.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let stale_tmp = file_name.starts_with(&tmp_prefix)
            && file_name.ends_with(".tmp")
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= STALE_TMP_AGE);
        if (file_name.starts_with(&corrupt_prefix) || stale_tmp)
            && let Err(e) = std::fs::remove_file(entry.path())
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %e, "auth: could not remove a leftover credential copy on logout");
        }
    }
}

/// Whether `auth_file` still holds a saved API key (the `fuigo::api_key` scope).
pub(crate) fn saved_api_key_present(auth_file: &Path) -> bool {
    read_auth_json(auth_file).is_ok_and(|map| map.contains_key(API_KEY_SCOPE))
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod write_fallback_tests {
    use super::*;

    fn sample_store() -> AuthStore {
        let mut map = AuthStore::new();
        map.insert(
            API_KEY_SCOPE.to_owned(),
            FuigoAuth {
                key: "secret-key".to_owned(),
                auth_mode: AuthMode::ApiKey,
                ..Default::default()
            },
        );
        map
    }

    fn read_key(path: &Path) -> Option<String> {
        read_auth_json(path)
            .ok()
            .and_then(|m| m.get(API_KEY_SCOPE).map(|a| a.key.clone()))
    }

    fn fake_storage_full(_: &Path, _: &AuthStore) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
    }

    fn fake_permission_denied(_: &Path, _: &AuthStore) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    /// Simulates an in-place write that destroys the old content (truncating it) and then fails partway.
    /// This is the torn-write case the rollback must recover from.
    fn fake_truncate_then_fail(path: &Path, _: &AuthStore) -> std::io::Result<()> {
        crate::util::secure_file::open_secure_file(path)?; // truncates to 0 bytes
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
    }

    #[test]
    fn in_place_write_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_in_place(&path, &sample_store()).unwrap();
        assert_eq!(read_key(&path).as_deref(), Some("secret-key"));
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_in_place(&path, &sample_store()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "in-place write must stay 0o600");
    }

    #[cfg(unix)]
    #[test]
    fn write_tightens_preexisting_world_readable_auth_json() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(&path, b"{}").unwrap();
        let mut loose = std::fs::metadata(&path).unwrap().permissions();
        loose.set_mode(0o644);
        std::fs::set_permissions(&path, loose).unwrap();

        write_auth_json(&path, &sample_store()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "rewrite must tighten preexisting open perms"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_tightens_world_readable_auth_json() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json(&path, &sample_store()).unwrap();
        let mut loose = std::fs::metadata(&path).unwrap().permissions();
        loose.set_mode(0o644);
        std::fs::set_permissions(&path, loose).unwrap();

        let _ = read_auth_json(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "load must tighten open auth.json perms"
        );
    }

    /// A `StorageFull` (ENOSPC) failure on the atomic path must fall back to the in-place write so the credential still lands on disk.
    #[test]
    fn falls_back_to_in_place_on_storage_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_with(&path, &sample_store(), fake_storage_full).unwrap();
        assert_eq!(
            read_key(&path).as_deref(),
            Some("secret-key"),
            "disk-full atomic write must fall back to a successful in-place write"
        );
    }

    /// A refused temp file (a sandbox that grants only the store) falls back to rewriting the existing store.
    #[test]
    fn a_refused_atomic_write_rewrites_an_existing_store_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(&path, "{}").unwrap();
        // The same file, whatever happens at the path
        let open = File::open(&path).unwrap();
        write_auth_json_with(&path, &sample_store(), fake_permission_denied).unwrap();
        assert_eq!(read_key(&path).as_deref(), Some("secret-key"));
        let seen = std::io::read_to_string(open).unwrap();
        assert_eq!(seen, std::fs::read_to_string(&path).unwrap());
    }

    /// An ordinary save replaces the store by a rename: the old file is never written to, so a plain-JSON reader (an
    /// older version) never meets anything but a whole store; nothing is left beside it.
    #[test]
    fn an_ordinary_save_renames_and_never_touches_the_old_store() {
        use std::io::{Read, Seek};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json(&path, &sample_store()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut old = File::open(&path).unwrap();
        let mut store = sample_store();
        store.insert(
            "other-scope".to_owned(),
            FuigoAuth {
                key: "k".repeat(600),
                auth_mode: AuthMode::ApiKey,
                ..Default::default()
            },
        );
        write_auth_json(&path, &store).unwrap();
        let mut seen = Vec::new();
        old.rewind().unwrap();
        old.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, before, "the replaced file is untouched");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            serde_json::to_vec_pretty(&store).unwrap()
        );
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["auth.json"]);
    }

    /// While a sandboxed session pins the store it keeps its inode across writes, longer and shorter; the pin's own open
    /// file sees each new store.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pinned_store_keeps_its_inode() {
        use std::io::{Read, Seek};
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json(&path, &sample_store()).unwrap();
        let ino = std::fs::metadata(&path).unwrap().ino();
        // What `fuigo_secrets::in_place::pin` holds
        let mut pin = File::open(&path).unwrap();
        pin.lock_shared().unwrap();
        for key in ["k".repeat(600), "short".to_owned()] {
            let mut store = sample_store();
            store.insert(
                "other-scope".to_owned(),
                FuigoAuth {
                    key,
                    auth_mode: AuthMode::ApiKey,
                    ..Default::default()
                },
            );
            write_auth_json(&path, &store).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino, "inode kept");
            let mut seen = Vec::new();
            pin.rewind().unwrap();
            pin.read_to_end(&mut seen).unwrap();
            assert_eq!(seen, serde_json::to_vec_pretty(&store).unwrap());
        }
    }

    /// A symlinked store (never granted by a sandbox) is not written through by the in-place path.
    #[cfg(unix)]
    #[test]
    fn permission_denied_fallback_does_not_follow_a_symlinked_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let target = dir.path().join("elsewhere.json");
        std::fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let err = write_auth_json_with(&path, &sample_store(), fake_permission_denied).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }

    /// A rewrite killed once its record of the new store is complete, the front half overwritten: every reader gets the new
    /// store, the corrupt-store recovery leaves the file alone, and the next write leaves plain JSON.
    #[test]
    fn a_store_left_by_a_killed_rewrite_reads_as_the_new_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let new = serde_json::to_vec_pretty(&sample_store()).unwrap();
        let half = new.len() / 2;
        std::fs::write(
            &path,
            [&new[..half], b"old-tail\"}}", b"\x02", &new, b"\x03"].concat(),
        )
        .unwrap();
        assert_eq!(read_key(&path).as_deref(), Some("secret-key"));
        assert_eq!(read_auth_json_strict(&path).unwrap().len(), 1);
        assert!(backup_corrupt_auth_file(&path).is_none());
        let map = read_auth_json_or_empty_recovering_corrupt(&path).unwrap();
        write_auth_json(&path, &map).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), new);
        // Anything else that is not JSON is an error for both readers, never an empty (signed-out) store
        std::fs::write(&path, &new[..half]).unwrap();
        for result in [read_auth_json(&path), read_auth_json_strict(&path)] {
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        }
    }

    /// Other errors, and a permission error with no store yet, propagate unchanged and must NOT trigger the in-place fallback.
    #[test]
    fn propagates_non_storage_full_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let err = write_auth_json_with(&path, &sample_store(), fake_permission_denied).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!path.exists(), "non-ENOSPC failure must not write the file");
    }

    /// The normal (real atomic) path still works end to end.
    #[test]
    fn atomic_write_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json(&path, &sample_store()).unwrap();
        assert_eq!(read_key(&path).as_deref(), Some("secret-key"));
    }

    /// On a failed atomic write, the `TmpReclaim` guard must remove the temp file so no orphan accumulates.
    /// Here `auth.json` is a directory, so the `rename` fails after the temp file is written.
    #[test]
    fn atomic_write_reclaims_tmp_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::create_dir(&path).unwrap();

        assert!(
            write_auth_json_atomic(&path, &sample_store()).is_err(),
            "rename onto a directory must fail"
        );

        let orphans: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            orphans.is_empty(),
            "TmpReclaim must remove the temp file on failure: {orphans:?}"
        );
    }

    /// A fallback write that truncates then fails must roll back to the prior bytes instead of leaving an empty/torn file.
    /// Otherwise a second disk-full failure would destroy a previously-valid credential.
    #[test]
    fn in_place_restores_prior_bytes_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        // Seed a valid prior credential.
        write_auth_json_in_place(&path, &sample_store()).unwrap();
        assert_eq!(read_key(&path).as_deref(), Some("secret-key"));

        let mut replacement = AuthStore::new();
        replacement.insert(
            API_KEY_SCOPE.to_owned(),
            FuigoAuth {
                key: "replacement-key".to_owned(),
                auth_mode: AuthMode::ApiKey,
                ..Default::default()
            },
        );
        let err = write_auth_json_in_place_with(&path, &replacement, fake_truncate_then_fail)
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::StorageFull);
        assert_eq!(
            read_key(&path).as_deref(),
            Some("secret-key"),
            "a failed in-place write must restore the prior credential, not leave an empty file"
        );
    }

    /// Rollback after a failed write must keep the file owner-only (0o600).
    #[cfg(unix)]
    #[test]
    fn in_place_restore_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_in_place(&path, &sample_store()).unwrap();
        let _ = write_auth_json_in_place_with(&path, &sample_store(), fake_truncate_then_fail);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "restored file must stay 0o600");
    }
}

#[cfg(test)]
mod p167_auth_path_tests {
    use super::*;

    #[test]
    fn p167_auth_path_override_wins_as_given() {
        let home = Path::new("/h/.fuigo");
        assert_eq!(resolve_auth_json_path(None, home), home.join("auth.json"));
        // As the auth manager always did: a set-but-empty override is not the default login.
        assert_eq!(
            resolve_auth_json_path(Some(String::new()), home),
            PathBuf::new()
        );
        assert_eq!(
            resolve_auth_json_path(Some("/elsewhere/creds.json".into()), home),
            PathBuf::from("/elsewhere/creds.json")
        );
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create and corrupt files in test-owned temp dirs"
)]
mod s1_f4_clear_api_key_tests {
    use super::*;

    #[test]
    fn clear_api_key_errors_when_the_store_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let garbage = br#"{"fuigo::api_key": {"key": "sk\u002dsecret", "#;
        std::fs::write(&path, garbage).unwrap();
        let flock = super::super::manager::lock::lock_auth_file_blocking(
            &path,
            super::super::manager::AUTH_LOCK_TIMEOUT,
        )
        .into_io_result()
        .unwrap();
        let err = clear_api_key_locked(&path, &flock)
            .expect_err("an unreadable store must not report the key cleared");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            garbage,
            "the file is left untouched"
        );
    }

    #[test]
    fn clear_api_key_treats_a_missing_file_as_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let flock = super::super::manager::lock::lock_auth_file_blocking(
            &path,
            super::super::manager::AUTH_LOCK_TIMEOUT,
        )
        .into_io_result()
        .unwrap();
        clear_api_key_locked(&path, &flock).unwrap();
    }
}

#[cfg(test)]
mod s1_f8_atomic_replace_guard {
    /// Audit S1-F8 (source-level guard; the Windows path cannot run on the build box): the atomic writer must never
    /// delete `auth.json` before the rename, because `std::fs::rename` already replaces an existing file on Windows.
    #[test]
    fn atomic_writer_does_not_delete_the_target_before_rename() {
        let source = include_str!("storage.rs");
        let start = source
            .find(concat!("fn write_auth_json", "_atomic("))
            .unwrap();
        let end = source
            .find(concat!("fn write_auth_json", "_in_place("))
            .unwrap();
        let body = &source[start..end];
        assert!(
            !body.contains(concat!("remove_file(", "auth_file)")),
            "the target is deleted before the rename"
        );
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create files in test-owned temp dirs"
)]
mod s1_f7_secret_file_tests {
    use super::*;

    /// Audit S1-F7: the temp file is created exclusively; a symlink or a file already at the path is never written through.
    #[cfg(unix)]
    #[test]
    fn temp_file_is_never_written_through_a_symlink_or_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let link = dir.path().join("auth.json.1.0.tmp");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(write_store_to_new(&link, &AuthStore::new()).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

        let existing = dir.path().join("auth.json.2.0.tmp");
        std::fs::write(&existing, "old").unwrap();
        let err = write_store_to_new(&existing, &AuthStore::new()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "old");
    }

    #[test]
    fn atomic_write_uses_a_fresh_unpredictable_temp_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_atomic(&path, &AuthStore::new()).unwrap();
        write_auth_json_atomic(&path, &AuthStore::new()).unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
