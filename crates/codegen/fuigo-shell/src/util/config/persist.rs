use super::load::load_config_from_toml;
use super::mcp::{Config, user_config_path};
use anyhow::Result;
use fuigo_agent::prompt::skills::SkillsConfig;
use toml::Value as TomlValue;
use toml::map::Map as TomlMap;
/// Process-LOCAL write lock for `~/.fuigo/config.toml`.
/// Serializes the read-modify-write in [`update_config`] so two rapid settings toggles in THIS process can't interleave and clobber each other.
/// It does nothing across processes — the pager and the shell are separate processes — so every writer also takes
/// `fuigo_config::fs_atomic::lock_config_for_write`'s file lock (through `edit_locked`), which every config writer contends on; see [`update_config`].
static SAVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Blank (first-run 0-byte file) is an empty table; other unparseable TOML is an error so a silent fallback cannot drop unmodeled sections.
pub(crate) fn parse_existing_config_toml(s: &str) -> Result<TomlValue, toml::de::Error> {
    if s.trim().is_empty() {
        return Ok(TomlValue::Table(TomlMap::new()));
    }
    toml::from_str(s)
}
/// The user config file `root` with `config`'s modeled sections merged in:
/// what a settings save writes over a file holding `root`. Unmodeled keys and
/// sections are kept (see [`merge_section`]).
fn render_settings(mut root: TomlValue, config: &Config) -> TomlValue {
    if !matches!(root, TomlValue::Table(_)) {
        root = TomlValue::Table(TomlMap::new());
    }
    let table = root.as_table_mut().expect("root must be a table");
    merge_section(table, "cli", &config.cli);
    merge_section(table, "models", &config.models);
    merge_section(table, "ui", &config.ui);
    merge_section(table, "harness", &config.harness);
    merge_section(table, "session", &config.session);
    merge_ask_user_question_section(table, &config.ask_user_question);
    if config.privacy == super::mcp::PrivacyConfig::default() {
        table.remove("privacy");
    } else {
        merge_section(table, "privacy", &config.privacy);
    }
    if config.consent == super::consent::ConsentConfig::default() {
        table.remove("consent");
    } else {
        if let Some(TomlValue::Table(section)) = table.get_mut("consent") {
            section.remove("answers");
        }
        merge_section(table, "consent", &config.consent);
    }
    if config.skills == SkillsConfig::default() {
        table.remove("skills");
    } else {
        merge_section(table, "skills", &config.skills);
    }
    merge_section(table, "telemetry", &config.telemetry);
    merge_section(table, "features", &config.features);
    root
}

/// The raw table and the loaded settings of one version of the user config
/// file, or why a settings save must not rewrite it. `current` is what
/// `fs_atomic::edit_locked` read; the loader's view is
/// `fuigo_config::parse_user_config_layer` of the same bytes (what
/// `load_from_disk` gives for a file holding them).
fn settings_view(
    path: &std::path::Path,
    current: fuigo_config::fs_atomic::Current<'_>,
) -> Result<(SettingsFile, Config)> {
    // Only a missing file is an empty config. A hard read error (EACCES,
    // EIO) treated as empty would let the write replace a file this process
    // could not read, erasing every setting in it.
    let text = current_str(current).map_err(|e| {
        anyhow::anyhow!(
            "refusing to overwrite {}: it could not be read ({e})",
            path.display()
        )
    })?;
    let text = text.unwrap_or_default();
    let unparseable = |parse_err: &dyn std::fmt::Display| {
        anyhow::anyhow!(
            "refusing to overwrite unparseable {}: {}; save a backup \
                 and fix the syntax error before retrying",
            path.display(),
            parse_err,
        )
    };
    let root = parse_existing_config_toml(text).map_err(|e| unparseable(&e))?;
    // The save edits this document in place, so comments, ordering and keys
    // the code does not model are kept (W-CLI-08). shortcut: `toml_edit` 0.22
    // parses TOML 1.0 and the loader's `toml` 0.9 parses 1.1, so a file using
    // 1.1-only syntax keeps the whole-section render it always had; drop the
    // fallback when `toml_edit` moves to a 1.1 parser.
    let file = match text.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => SettingsFile::Document(doc),
        Err(_) => SettingsFile::Table(root),
    };
    // A loader failure is not an empty config. Defaulting here meant a file
    // that parses as TOML but fails semantic validation (bad version
    // overrides, say) was rewritten from defaults, silently discarding every
    // modeled field the user had set.
    let loaded = fuigo_config::parse_user_config_layer(text).map_err(|e| {
        anyhow::anyhow!("refusing to rewrite config.toml: it could not be loaded ({e})")
    })?;
    Ok((file, load_config_from_toml(&loaded)))
}

/// The user config file as a settings save edits it.
enum SettingsFile {
    Document(toml_edit::DocumentMut),
    /// Parsed by `toml` only (TOML 1.1 syntax): rendered whole, as before W-CLI-08.
    Table(TomlValue),
}

/// What a settings save writes: `doc` (the file as read) with only the keys
/// `f` changed. `before` and `after` are serialized through [`render_settings`]
/// (the one list of modeled sections); a key whose value differs is set, and a
/// key is removed only when it was present before and is absent after (`f`
/// cleared it). A key absent from both -- not modeled, or skipped on
/// serialize, like a security key -- is never touched, also when its whole
/// section is cleared (W-CLI-08).
fn render_settings_edit(
    file: SettingsFile,
    before: &Config,
    after: &Config,
    pin: Option<&str>,
) -> Result<Vec<u8>> {
    let serialized = |cfg| match render_settings(TomlValue::Table(TomlMap::new()), cfg) {
        TomlValue::Table(t) => t,
        _ => TomlMap::new(),
    };
    let (mut before, after) = (serialized(before), serialized(after));
    pin_over_lower_tiers(&mut before, &after, pin);
    let mut doc = match file {
        SettingsFile::Document(doc) => doc,
        SettingsFile::Table(mut root) => {
            if let TomlValue::Table(t) = &mut root {
                apply_diff_to_map(t, &before, &after);
            }
            return Ok(toml::to_string_pretty(&root)?.into_bytes());
        }
    };
    write_changed_keys(doc.as_table_mut(), false, &before, &after)?;
    Ok(doc.to_string().into_bytes())
}

/// `ui` keys that always serialize, so an explicit choice equal to the code
/// default is indistinguishable from "untouched". When the save sets `pin`, one
/// of those keys, and a managed tier sets it to a different value, drop it from
/// `before` so the save writes the user's value and it keeps winning over that
/// tier (layer order: managed < user). A save of any other setting leaves the
/// managed value in force.
fn pin_over_lower_tiers(
    before: &mut TomlMap<String, TomlValue>,
    after: &TomlMap<String, TomlValue>,
    pin: Option<&str>,
) {
    let Some(key) = pin else {
        return;
    };
    let tiers = [
        crate::config::load_managed_config(),
        crate::config::load_system_managed_config(),
    ];
    let (Some(TomlValue::Table(b)), Some(TomlValue::Table(a))) =
        (before.get_mut("ui"), after.get("ui"))
    else {
        return;
    };
    let differs = tiers.iter().flatten().any(|t| {
        t.get("ui")
            .and_then(|u| u.get(key))
            .is_some_and(|v| Some(v) != a.get(key))
    });
    if differs {
        b.remove(key);
    }
}

/// [`write_changed_keys`] for the TOML 1.1 fallback, which holds a plain table.
fn apply_diff_to_map(
    dst: &mut TomlMap<String, TomlValue>,
    before: &TomlMap<String, TomlValue>,
    after: &TomlMap<String, TomlValue>,
) {
    let empty = TomlMap::new();
    for (key, new) in after {
        let old = before.get(key);
        if old == Some(new) {
            continue;
        }
        if let TomlValue::Table(new) = new {
            let old = match old {
                Some(TomlValue::Table(old)) => old,
                _ => &empty,
            };
            let slot = dst
                .entry(key.clone())
                .or_insert_with(|| TomlValue::Table(TomlMap::new()));
            if !slot.is_table() {
                *slot = TomlValue::Table(TomlMap::new());
            }
            if let TomlValue::Table(sub) = slot {
                apply_diff_to_map(sub, old, new);
            }
        } else {
            dst.insert(key.clone(), new.clone());
        }
    }
    for (key, old) in before.iter().filter(|(k, _)| !after.contains_key(*k)) {
        match (old, dst.get_mut(key)) {
            (TomlValue::Table(old), Some(TomlValue::Table(sub))) => {
                apply_diff_to_map(sub, old, &empty);
            }
            _ => {
                dst.remove(key);
            }
        }
    }
}

/// Apply the `before` -> `after` change to `dst`; `inline` says whether `dst`
/// is an inline table (a new sub-table must then be inline too).
fn write_changed_keys(
    dst: &mut dyn toml_edit::TableLike,
    inline: bool,
    before: &TomlMap<String, TomlValue>,
    after: &TomlMap<String, TomlValue>,
) -> Result<()> {
    for (key, new) in after {
        let old = before.get(key);
        if old == Some(new) {
            continue;
        }
        if let TomlValue::Table(new) = new {
            let empty = TomlMap::new();
            let old = match old {
                Some(TomlValue::Table(old)) => old,
                _ => &empty,
            };
            if !dst.get(key).is_some_and(toml_edit::Item::is_table_like) {
                let table = if inline {
                    toml_edit::Item::Value(toml_edit::InlineTable::new().into())
                } else {
                    let mut table = toml_edit::Table::new();
                    table.set_implicit(true);
                    toml_edit::Item::Table(table)
                };
                dst.insert(key, table);
            }
            let Some(item) = dst.get_mut(key) else {
                continue;
            };
            let inline = item.is_inline_table();
            let Some(sub) = item.as_table_like_mut() else {
                continue;
            };
            write_changed_keys(sub, inline, old, new)?;
            continue;
        }
        let mut value: toml_edit::Value = new.to_string().parse()?;
        match dst.get_mut(key) {
            // Keep the spacing and any trailing comment of the line it replaces.
            Some(toml_edit::Item::Value(existing)) => {
                *value.decor_mut() = existing.decor().clone();
                *existing = value;
            }
            _ => {
                dst.insert(key, toml_edit::Item::Value(value));
            }
        }
    }
    for (key, old) in before.iter().filter(|(k, _)| !after.contains_key(*k)) {
        match (old, dst.get_mut(key)) {
            // A section that serializes empty now (every field cleared) loses
            // only the keys it modeled; keys it does not model stay.
            (TomlValue::Table(old), Some(item)) if item.is_table_like() => {
                let inline = item.is_inline_table();
                let Some(sub) = item.as_table_like_mut() else {
                    continue;
                };
                write_changed_keys(sub, inline, old, &TomlMap::new())?;
            }
            _ => {
                dst.remove(key);
            }
        }
    }
    Ok(())
}

/// Acquire the process-local [`SAVE_LOCK`] used by [`update_config`].
/// Callers that mutate the file directly (marketplace add/remove) hold it so they can't interleave with a settings save in THIS process.
/// It says nothing about other processes: those callers also take `fuigo_config::fs_atomic::lock_config_for_write` on the file itself.
pub(crate) async fn lock_config_writes() -> tokio::sync::MutexGuard<'static, ()> {
    SAVE_LOCK.lock().await
}
/// Read a file, treating only `NotFound` as empty.
/// Hard read errors (EACCES, EIO) propagate so callers don't clobber an unreadable file on the next write.
pub(crate) fn read_to_string_or_empty(path: &std::path::Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}
/// The lock file a read-modify-write of `path` takes: `<path>.lock` beside the
/// user's `config.toml` (the lock every writer of that file has always taken),
/// and for any other file -- a project's `.fuigo/config.toml`, which sits in
/// the user's repository -- a lock under `~/.fuigo/locks/` named by a hash of
/// the file's absolute path, so no lock file is dropped into the repository.
/// Every writer of one file gets the same lock file from this function.
pub(crate) fn rmw_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    if path == user_config_path().as_path() {
        return fuigo_config::fs_atomic::config_lock_path(path);
    }
    // The identity rules (the directory resolved component by component, so
    // a symlinked project directory and the real path agree, and the identity
    // does not change when the first writer creates a missing `.fuigo`) live in
    // `fuigo_config::fs_atomic::lock_path_in` since P72, shared with the other
    // crates' state-file writers; the lock names are unchanged.
    fuigo_config::fs_atomic::lock_path_in(
        &crate::util::fuigo_home::fuigo_home().join("locks"),
        "config",
        path,
    )
}

/// Read-modify-write the config file `path` through the shared helper
/// (`fuigo_config::fs_atomic::edit_locked_with_lock`): under [`SAVE_LOCK`] and
/// the cross-process lock [`rmw_lock_path`] names, with the temp filled and
/// synced outside the file lock, renamed only if the file is still the version
/// `edit` was given, and removed on every failure. The replacement keeps the
/// file's mode exactly (a new file is `0600`) and replaces a symlink at
/// `path`, as these writers always did.
///
/// `edit` decides from the bytes it is given (it may run more than once, so it
/// must have no side effects). Write failures read `failed to write <path>: …`.
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file, outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) async fn edit_config_file<T: Send + 'static>(
    path: &std::path::Path,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>
    + Send
    + 'static,
) -> Result<T> {
    edit_config_file_with(
        path,
        fuigo_config::fs_atomic::stage_atomically_keeping_mode,
        edit,
    )
    .await
}

/// How a writer turns new contents into a staged temp beside `path`.
pub(crate) type StageFn =
    fn(&std::path::Path, &[u8]) -> std::io::Result<fuigo_config::fs_atomic::StagedReplacement>;

/// [`edit_config_file`] with the writer's own staging policy (mode, links).
pub(crate) async fn edit_config_file_with<T: Send + 'static>(
    path: &std::path::Path,
    stage: StageFn,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>
    + Send
    + 'static,
) -> Result<T> {
    let guard = SAVE_LOCK.lock().await;
    let path = path.to_path_buf();
    // `flock` and the fsync block, so they never run on the reactor. The
    // process-local lock moves into the worker with the file lock it takes, so
    // a cancelled caller cannot release it while the commit is still running.
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        edit_config_file_blocking_with(&path, stage, edit)
    })
    .await
    .map_err(|e| anyhow::anyhow!("config write task failed: {e}"))?
}

/// [`edit_config_file`] for a caller already on a blocking thread. Takes the
/// cross-process lock only (not [`SAVE_LOCK`], which an async caller holds).
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file, outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) fn edit_config_file_blocking<T>(
    path: &std::path::Path,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>,
) -> Result<T> {
    edit_config_file_blocking_with(
        path,
        fuigo_config::fs_atomic::stage_atomically_keeping_mode,
        edit,
    )
}

/// [`edit_config_file_blocking`] with the writer's own staging policy.
pub(crate) fn edit_config_file_blocking_with<T>(
    path: &std::path::Path,
    stage: StageFn,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>,
) -> Result<T> {
    use fuigo_config::fs_atomic::EditError;
    edit_config_file_raw(path, stage, edit).map_err(|e| match e {
        EditError::Edit(e) => e,
        EditError::Lock(e) => anyhow::Error::from(e),
        EditError::Write(e) => anyhow::anyhow!("failed to write {}: {e}", path.display()),
    })
}

/// [`edit_config_file_blocking_with`] with the helper's error kept apart (lock,
/// write, or the edit's own), for a caller that words each one itself.
#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file, outside the at-rest roots (sessions/, logs/)"
)]
pub(crate) fn edit_config_file_raw<T>(
    path: &std::path::Path,
    stage: StageFn,
    edit: impl FnMut(fuigo_config::fs_atomic::Current<'_>) -> Result<fuigo_config::fs_atomic::Edit<T>>,
) -> Result<T, fuigo_config::fs_atomic::EditError<anyhow::Error>> {
    fuigo_config::fs_atomic::edit_locked_with_lock(
        path,
        &rmw_lock_path(path),
        |bytes| stage(path, bytes),
        edit,
    )
}

/// The text an edit was handed: `None` for a missing file; the read error, or
/// `InvalidData` for bytes that are not UTF-8 (what `read_to_string` gave).
pub(crate) fn current_str(
    current: fuigo_config::fs_atomic::Current<'_>,
) -> std::io::Result<Option<&str>> {
    match current {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => std::str::from_utf8(bytes).map(Some).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        }),
        Err(e) => Err(std::io::Error::new(e.kind(), e.to_string())),
    }
}
/// Merge `[toolset.ask_user_question]` into the root table.
/// `[toolset]` is deliberately NOT merged wholesale, so only this settings-writable sub-table round-trips.
/// It carries runtime-only structs (`web_search` sampler etc.) whose serialized defaults must never land in the user file.
fn merge_ask_user_question_section(
    table: &mut TomlMap<String, TomlValue>,
    ask: &crate::tools::config::AskUserQuestionToolConfig,
) {
    if ask.timeout_enabled.is_none() && ask.timeout_secs.is_none() {
        return;
    }
    let toolset = table
        .entry("toolset".to_string())
        .or_insert_with(|| TomlValue::Table(TomlMap::new()));
    if !matches!(toolset, TomlValue::Table(_)) {
        *toolset = TomlValue::Table(TomlMap::new());
    }
    if let TomlValue::Table(toolset_table) = toolset {
        merge_section(toolset_table, "ask_user_question", ask);
    }
}
/// Merge serialized fields of `value` into `table[key]`, preserving any existing keys not present in the serialized output.
/// This prevents `save_config_locked` round-trips from silently dropping unmodeled fields (e.g. pager-written `show_timestamps`, `auto_dark_theme`).
/// Deep-merge `incoming` into `existing`: nested tables recurse; scalars replace.
fn merge_toml_tables(
    existing: &mut TomlMap<String, TomlValue>,
    incoming: TomlMap<String, TomlValue>,
) {
    for (field_key, field_val) in incoming {
        match (existing.get_mut(&field_key), field_val) {
            (Some(TomlValue::Table(dst)), TomlValue::Table(src)) => {
                merge_toml_tables(dst, src);
            }
            (_, v) => {
                existing.insert(field_key, v);
            }
        }
    }
}
fn merge_section<T: serde::Serialize>(
    table: &mut TomlMap<String, TomlValue>,
    key: &str,
    value: &T,
) {
    match TomlValue::try_from(value) {
        Ok(TomlValue::Table(new_fields)) if !new_fields.is_empty() => {
            let section = table
                .entry(key.to_string())
                .or_insert_with(|| TomlValue::Table(TomlMap::new()));
            if let TomlValue::Table(existing) = section {
                merge_toml_tables(existing, new_fields);
            } else {
                *section = TomlValue::Table(new_fields);
            }
        }
        Ok(TomlValue::Table(_)) => {}
        Ok(_) | Err(_) => {
            table.remove(key);
        }
    }
}
/// Update settings with a read-modify-write, preserving unrelated fields.
///
/// The shared optimistic read-modify-write (P72; `fuigo_config::fs_atomic`'s
/// `Snapshot` and `commit_if_unchanged`, the steps of `edit_locked`): `f` is run on the
/// settings loaded from the file's current version, the result is rendered
/// over that version, the replacement is filled and synced with NO lock held,
/// and it is renamed under `config.toml.lock` only if the file is still that
/// version. Otherwise `f` runs again on the newer version (after two such
/// passes, the whole cycle runs under the lock). So `f` always decides from
/// exactly the version its result replaces -- a read-dependent change (bump a
/// version, append to a list) sees every other writer's change, as under the
/// old fully locked save -- while the `fsync` no longer runs under the lock
/// every other `config.toml` writer contends on.
///
/// `f` may therefore run more than once; it must only change the `Config` it
/// is given (no other side effects), which is why it is `FnMut`. It runs on
/// the caller's task (it may borrow from the caller); every read, the staging
/// and the commit run on the blocking pool.
///
/// [`SAVE_LOCK`] still orders this process's settings saves and marketplace
/// writers. If this future is cancelled while a commit runs, an optimistic
/// commit still renames only over the version `f` decided from; the locked
/// cycle's locks move into the task that commits.
///
/// # Errors
///
/// A file that cannot be read, parsed or loaded is refused, never rewritten
/// from defaults. A lock wait that makes no progress for
/// `fuigo_config::fs_atomic::CONFIG_LOCK_MAX_WAIT` surfaces as a `TimedOut`
/// I/O error rather than a hang.
pub async fn update_config<F>(f: F) -> Result<()>
where
    F: FnMut(&mut Config),
{
    update_config_inner(f, false, None).await
}

/// [`update_config`] for the user's own choice of `[ui].<key>`, one of the keys that always serialize: the
/// value is written even when it equals the built-in default, so it keeps winning over a managed tier.
pub async fn update_ui_choice<F>(key: &'static str, f: F) -> Result<()>
where
    F: FnMut(&mut Config),
{
    update_config_inner(f, false, Some(key)).await
}

/// [`update_config`] for a change the USER made through Fuigo's own UI (the Shift+Tab mode switch): on success the hash of the
/// exact bytes written goes into the self-write ledger, which is what lets the peer integrity watch tell this write from a model's.
pub async fn update_config_as_user<F>(f: F) -> Result<()>
where
    F: FnMut(&mut Config),
{
    update_config_inner(f, true, None).await
}

/// Only locking or replacing the file failed, as distinct from refusing the edit.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigWriteFailure(String);

#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: a config file, outside the at-rest roots (sessions/, logs/)"
)]
async fn update_config_inner<F>(mut f: F, record: bool, pin: Option<&'static str>) -> Result<()>
where
    F: FnMut(&mut Config),
{
    use fuigo_config::fs_atomic::{EditError, Snapshot, StagedReplacement};
    let guard = SAVE_LOCK.lock().await;
    let path = user_config_path();
    let lock_path = fuigo_config::fs_atomic::config_lock_path(&path);
    let write_err = |e: EditError<std::convert::Infallible>, path: &std::path::Path| match e {
        EditError::Lock(e) => {
            let failure = ConfigWriteFailure(e.to_string());
            anyhow::Error::from(e).context(failure)
        }
        EditError::Write(e) => {
            ConfigWriteFailure(format!("failed to write {}: {e}", path.display())).into()
        }
        EditError::Edit(never) => match never {},
    };
    // `f` decides on this (async) side, as it borrows from the caller; every
    // read, the staging (`fsync`) and the commit run on the blocking pool.
    // An existing file keeps its mode minus any group/world bits: this file
    // can hold credentials (the Claude import writes environment values into
    // it), and a config created under a permissive umask would otherwise stay
    // world-readable forever because each rewrite restored it. A new file is
    // `0600`.
    for _ in 0..OPTIMISTIC_SETTINGS_PASSES {
        let snapshot = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                fuigo_config::fs_atomic::sweep_stale_temps_once(&path);
                Snapshot::take(&path)
            })
            .await
            .map_err(|e| anyhow::anyhow!("config read task failed: {e}"))?
        };
        let snapshot = match snapshot {
            Ok(Some(snapshot)) => snapshot,
            // A path through a symlink, or Windows: the locked cycle below.
            Ok(None) => break,
            // Written while read: try again.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Unreadable: the locked cycle meets (and reports) the error.
            Err(_) => break,
        };
        let (file, mut cfg) = settings_view(&path, snapshot.current())?;
        let before = cfg.clone();
        f(&mut cfg);
        let contents = render_settings_edit(file, &before, &cfg, pin)?;
        let own = record.then(|| super::self_writes::sha256_hex(&contents));
        let committed = {
            let (path, lock_path) = (path.clone(), lock_path.clone());
            tokio::task::spawn_blocking(move || {
                // Staged (and synced) with no lock held; the commit takes the
                // lock and renames only if the file is still `snapshot`, so a
                // commit that outlives a cancelled caller can never overwrite
                // a newer version.
                let staged = fuigo_config::fs_atomic::stage_atomically_from_existing(
                    &path, &contents, 0o600,
                )
                .map_err(EditError::Write)?;
                fuigo_config::fs_atomic::commit_if_unchanged(&path, &lock_path, &snapshot, staged)
            })
            .await
            .map_err(|e| anyhow::anyhow!("config write task failed: {e}"))?
        };
        match committed {
            Ok(true) => {
                if let Some(h) = own {
                    super::self_writes::record_own_write(&h);
                }
                return Ok(());
            }
            // Overtaken by another writer: decide again from its version.
            Ok(false) => {}
            Err(e) => return Err(write_err(e, &path)),
        }
    }
    // Overtaken every time (sustained contention), or no optimistic pass
    // possible: the whole cycle under the lock, so the save always makes
    // progress. The lock moves into the task that commits, and is released
    // only after the rename, also if this future is cancelled meanwhile.
    let (lock, read) = {
        let (path, lock_path) = (path.clone(), lock_path.clone());
        tokio::task::spawn_blocking(move || {
            let lock = fuigo_config::fs_atomic::lock_file_for_write(&lock_path)
                .map_err(|e| write_err(EditError::Lock(e), &path))?;
            Ok::<_, anyhow::Error>((lock, std::fs::read(&path)))
        })
        .await
        .map_err(|e| anyhow::anyhow!("config read task failed: {e}"))??
    };
    let current = match &read {
        Ok(bytes) => Ok(Some(bytes.as_slice())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let (file, mut cfg) = settings_view(&path, current)?;
    let before = cfg.clone();
    f(&mut cfg);
    let contents = render_settings_edit(file, &before, &cfg, pin)?;
    let own = record.then(|| super::self_writes::sha256_hex(&contents));
    tokio::task::spawn_blocking(move || {
        let _locks = (lock, guard);
        fuigo_config::fs_atomic::stage_atomically_from_existing(&path, &contents, 0o600)
            .and_then(StagedReplacement::commit)
            .map_err(|e| write_err(EditError::Write(e), &path))
    })
    .await
    .map_err(|e| anyhow::anyhow!("config write task failed: {e}"))??;
    if let Some(h) = own {
        super::self_writes::record_own_write(&h);
    }
    Ok(())
}

/// Put `[ui].permission_mode` back to `restore` after a change the user made was not applied, but only while
/// the file still holds that change's `written` value, so a later save always wins. A user
/// write like [`update_config_as_user`]: the bytes written go into the self-write ledger.
pub async fn restore_ui_permission_mode(written: &str, restore: &str) -> Result<()> {
    use fuigo_config::fs_atomic::Edit;
    let path = user_config_path();
    let shown = path.clone();
    let (written, restore) = (written.to_owned(), restore.to_owned());
    let own = edit_config_file(&path, move |current| {
        let text = current_str(current)
            .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", shown.display()))?;
        let Some(text) = text else {
            return Ok(Edit::Keep(None));
        };
        let mut root = parse_existing_config_toml(text).map_err(|e| {
            anyhow::anyhow!("refusing to overwrite unparseable {}: {e}", shown.display())
        })?;
        let Some(ui) = root.get_mut("ui").and_then(TomlValue::as_table_mut) else {
            return Ok(Edit::Keep(None));
        };
        if ui.get("permission_mode").and_then(TomlValue::as_str) != Some(written.as_str()) {
            return Ok(Edit::Keep(None));
        }
        let contents = if let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() {
            let mut change = TomlMap::new();
            change.insert("permission_mode".into(), TomlValue::String(restore.clone()));
            let table = doc["ui"]
                .as_table_like_mut()
                .ok_or_else(|| anyhow::anyhow!("expected a ui table"))?;
            write_changed_keys(table, false, &TomlMap::new(), &change)?;
            doc.to_string().into_bytes()
        } else {
            ui.insert("permission_mode".into(), TomlValue::String(restore.clone()));
            toml::to_string_pretty(&root)?.into_bytes()
        };
        let hash = super::self_writes::sha256_hex(&contents);
        Ok(Edit::Replace {
            contents,
            value: Some(hash),
        })
    })
    .await?;
    if let Some(h) = own {
        super::self_writes::record_own_write(&h);
    }
    Ok(())
}

/// Optimistic passes [`update_config`] makes before its locked cycle (as
/// `fuigo_config::fs_atomic::edit_locked`).
const OPTIMISTIC_SETTINGS_PASSES: usize = 2;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "p61_cross_process_tests.rs"]
mod p61_cross_process_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "p72_tests.rs"]
mod p72_tests;
#[cfg(test)]
#[path = "persist_tests.rs"]
mod tests;
