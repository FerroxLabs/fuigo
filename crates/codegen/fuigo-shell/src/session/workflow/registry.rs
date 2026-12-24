use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use fuigo_workflow::{WorkflowMeta, extract_meta};

pub(crate) const MAX_WORKFLOW_SOURCE_BYTES: u64 = 1024 * 1024;
const MAX_WORKFLOW_NAME_BYTES: usize = 64;

pub(crate) struct BuiltinWorkflow {
    pub name: &'static str,
    pub script: &'static str,
    /// In the model-facing catalog. An unlisted one costs no prompt tokens, and only the user starts it: the model's tool
    /// refuses the name.
    pub listed: bool,
}

const SECOND_OPINION: &str = "second-opinion";

pub(crate) const BUILTIN_WORKFLOWS: &[BuiltinWorkflow] = &[
    BuiltinWorkflow {
        name: "deep-research",
        script: include_str!("../workflows/deep_research.rhai"),
        listed: true,
    },
    BuiltinWorkflow {
        name: SECOND_OPINION,
        script: include_str!("../workflows/second_opinion.rhai"),
        listed: false,
    },
    BuiltinWorkflow {
        name: "best-of-n",
        script: include_str!("../workflows/best_of_n.rhai"),
        listed: false,
    },
];

pub(crate) fn is_unlisted_builtin(name: &str) -> bool {
    BUILTIN_WORKFLOWS
        .iter()
        .any(|builtin| builtin.name == name && !builtin.listed)
}

/// `second-opinion` asks `workflows.advisor_model` unless the launch named a model.
pub(crate) fn fill_advisor_model(
    name: &str,
    args: &mut serde_json::Value,
    advisor_model: impl FnOnce() -> Option<String>,
) {
    if name == SECOND_OPINION
        && let Some(args) = args.as_object_mut()
        && args.get("model").is_none_or(serde_json::Value::is_null)
        && let Some(model) = advisor_model()
    {
        args.insert("model".into(), model.into());
    }
}

pub(crate) struct ResolvedWorkflow {
    pub meta: WorkflowMeta,
    pub script: String,
    pub source: WorkflowSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkflowSource {
    Builtin,
    Inline,
    File(PathBuf),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolveError {
    #[error("unknown workflow: {0}")]
    UnknownName(String),
    #[error(
        "invalid workflow name '{0}': expected 1-64 lowercase letters, digits, or single hyphens"
    )]
    InvalidName(String),
    #[error("ambiguous workflow '{name}': duplicate definitions in {scope} scope")]
    DuplicateName { name: String, scope: &'static str },
    #[error("workflow path is not trusted: {path} ({reason})")]
    UntrustedPath { path: String, reason: String },
    #[error("workflow source exceeds {limit} bytes: {path}")]
    SourceTooLarge { path: String, limit: u64 },
    #[error("invalid workflow filename '{0}': expected <safe-name>.rhai")]
    InvalidFilename(String),
    #[error("saved workflow filename '{filename}' must match meta.name '{name}'")]
    FilenameMismatch { filename: String, name: String },
    #[error("failed to read {path}: {error}")]
    Io { path: String, error: String },
    #[error("invalid workflow script: {0}")]
    Meta(#[from] fuigo_workflow::MetaError),
}

pub(crate) fn project_root(session_cwd: &Path) -> PathBuf {
    fuigo_workspace::session::git::find_git_root_from_path(session_cwd)
        .unwrap_or_else(|_| session_cwd.to_path_buf())
}

pub(crate) fn user_workflow_dir() -> PathBuf {
    crate::util::fuigo_home::fuigo_home().join("workflows")
}

/// Runtime-updated builtins from the GCS subagent bundle (`~/.fuigo/bundled/workflows`).
pub(crate) fn bundled_workflow_dir() -> PathBuf {
    crate::util::fuigo_home::fuigo_home()
        .join("bundled")
        .join("workflows")
}

pub(crate) struct WorkflowRegistry {
    entries: Vec<RegistryEntry>,
    duplicate_names: BTreeMap<String, &'static str>,
    /// Project and user files that a built-in of the same name hides: (name, scope, path).
    hidden_by_builtin: Vec<(String, &'static str, PathBuf)>,
}

struct RegistryEntry {
    meta: WorkflowMeta,
    script: String,
    source: WorkflowSource,
    source_label: &'static str,
    path: Option<PathBuf>,
}

fn builtin_meta_cache() -> &'static [(WorkflowMeta, &'static BuiltinWorkflow)] {
    static CACHE: std::sync::OnceLock<Vec<(WorkflowMeta, &'static BuiltinWorkflow)>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        BUILTIN_WORKFLOWS
            .iter()
            .filter_map(|builtin| {
                let meta = parse_workflow(builtin.script, None).ok()?;
                (meta.name == builtin.name && is_valid_workflow_name(builtin.name))
                    .then_some((meta, builtin))
            })
            .collect()
    })
}

pub(crate) fn warm_builtin_cache() {
    let _ = builtin_meta_cache();
}

fn cached_builtin_entries() -> Vec<RegistryEntry> {
    builtin_meta_cache()
        .iter()
        .map(|(meta, builtin)| RegistryEntry {
            meta: meta.clone(),
            script: builtin.script.to_string(),
            source: WorkflowSource::Builtin,
            source_label: "builtin",
            path: None,
        })
        .collect()
}

impl WorkflowRegistry {
    pub(crate) fn scan(session_cwd: Option<&Path>) -> Self {
        Self::scan_with_errors(session_cwd, None)
    }

    fn scan_with_errors(
        session_cwd: Option<&Path>,
        mut errors: Option<&mut Vec<WorkflowListing>>,
    ) -> Self {
        let mut entries = Vec::new();
        let mut duplicate_names = BTreeMap::new();

        // Bundled first so a GCS-shipped `deep-research.rhai` shadows include_str!.
        // Project/user still cannot override a compiled-in name
        let mut bundled_entries = scan_directory_in(
            &bundled_workflow_dir(),
            "bundled",
            None,
            errors.as_deref_mut(),
        );
        reject_same_scope_duplicates(&mut bundled_entries, "bundled", &mut duplicate_names);
        warn_unmanaged_shadows(&bundled_entries);
        merge_scope(&mut entries, bundled_entries);

        let mut builtin_entries = cached_builtin_entries();
        reject_same_scope_duplicates(&mut builtin_entries, "builtin", &mut duplicate_names);
        merge_scope(&mut entries, builtin_entries);

        let mut dirs = Vec::new();
        if let Some(cwd) = session_cwd
            && crate::agent::folder_trust::project_scope_allowed(cwd)
        {
            // Project workflows are repository content: pin the project root once and read every script contained to it
            let root = project_root(cwd);
            match fuigo_dirs::contained::PinnedRoot::pin(&root) {
                Ok(pinned) => dirs.push((
                    root.join(".fuigo").join("workflows"),
                    "project",
                    Some(pinned),
                )),
                Err(error) => {
                    tracing::debug!(%error, "cannot pin project root; skipping project workflows")
                }
            }
        }
        dirs.push((user_workflow_dir(), "user", None));

        let mut hidden_by_builtin = Vec::new();
        for (dir, source_label, contain) in dirs {
            let mut scoped =
                scan_directory_in(&dir, source_label, contain.as_ref(), errors.as_deref_mut());
            hidden_by_builtin.extend(scoped.iter().filter_map(|entry| {
                let path = entry.path.clone()?;
                is_compiled_in_builtin(&entry.meta.name)
                    .then(|| (entry.meta.name.clone(), source_label, path))
            }));
            reject_same_scope_duplicates(&mut scoped, source_label, &mut duplicate_names);
            merge_scope(&mut entries, scoped);
        }

        Self {
            entries,
            duplicate_names,
            hidden_by_builtin,
        }
    }

    /// What to tell the user when they launch the built-in `name` and a file of theirs has that name too: once per
    /// process and file. The text goes to the user's screen, where stderr does not reach (the TUI discards it).
    pub(crate) fn hidden_file_notice(&self, name: &str) -> Option<String> {
        static SEEN: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
        let mut seen = SEEN.lock().ok()?;
        let lines: Vec<String> = self
            .hidden_by_builtin
            .iter()
            .filter(|(hidden, _, path)| {
                hidden == name && seen.insert(path.to_string_lossy().into_owned())
            })
            .map(|(_, scope, path)| match *scope {
                "project" => format!("This project's workflow named '{name}' is not used."),
                _ => format!(
                    "This is the built-in '{name}'. Your own workflow {} is not used; rename the file and its \
                     meta.name to run it.",
                    fuigo_tty_utils::untrusted(path.display())
                ),
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    pub(crate) fn resolve_by_name(&self, name: &str) -> Result<ResolvedWorkflow, ResolveError> {
        validate_workflow_name(name)?;
        Ok(resolved_entry(self.resolve_entry(name)?))
    }

    fn resolve_entry(&self, name: &str) -> Result<&RegistryEntry, ResolveError> {
        if let Some(scope) = self.duplicate_names.get(name) {
            return Err(ResolveError::DuplicateName {
                name: name.to_string(),
                scope,
            });
        }
        self.entries
            .iter()
            .find(|entry| entry.meta.name == name)
            .ok_or_else(|| ResolveError::UnknownName(name.to_string()))
    }

    pub(crate) fn list(&self) -> Vec<WorkflowListing> {
        self.entries
            .iter()
            .map(|entry| WorkflowListing {
                name: entry.meta.name.clone(),
                description: entry.meta.description.clone(),
                when_to_use: entry.meta.when_to_use.clone(),
                source: entry.source_label,
                path: entry
                    .path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
            })
            .collect()
    }
}

fn resolved_entry(entry: &RegistryEntry) -> ResolvedWorkflow {
    ResolvedWorkflow {
        meta: entry.meta.clone(),
        script: entry.script.clone(),
        source: entry.source.clone(),
    }
}

fn merge_scope(entries: &mut Vec<RegistryEntry>, scoped: Vec<RegistryEntry>) {
    for entry in scoped {
        if !entries
            .iter()
            .any(|existing| existing.meta.name == entry.meta.name)
        {
            entries.push(entry);
        }
    }
}

fn name_counts(entries: &[RegistryEntry]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for entry in entries {
        *counts.entry(entry.meta.name.clone()).or_default() += 1;
    }
    counts
}

fn reject_same_scope_duplicates(
    entries: &mut Vec<RegistryEntry>,
    scope: &'static str,
    duplicates: &mut BTreeMap<String, &'static str>,
) {
    for (name, count) in name_counts(entries) {
        if count > 1 {
            duplicates.insert(name.clone(), scope);
            entries.retain(|entry| entry.meta.name != name);
        }
    }
}

#[cfg(test)]
fn scan_directory(dir: &Path, source_label: &'static str) -> Vec<RegistryEntry> {
    scan_directory_in(dir, source_label, None, None)
}

/// With `contain` set (project scope), the folder must resolve inside the pinned project root and each script is
/// read contained to it, so a `.fuigo` linked out of the project contributes nothing.
fn scan_directory_in(
    dir: &Path,
    source_label: &'static str,
    contain: Option<&fuigo_dirs::contained::PinnedRoot>,
    mut errors: Option<&mut Vec<WorkflowListing>>,
) -> Vec<RegistryEntry> {
    let Ok(dir_meta) = std::fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Vec::new();
    }
    if let Some(root) = contain
        && !fuigo_dirs::contained::is_contained(dir, root)
    {
        tracing::debug!(dir = %dir.display(), "workflow folder links outside the project; skipped");
        return Vec::new();
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("rhai"))
        .collect();
    paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));

    paths
        .into_iter()
        .filter_map(|path| {
            let script = read_trusted_source_in(&path, contain).ok()?;
            let meta = parse_scanned_workflow(&path, &script)
                .map_err(|error| {
                    if let Some(errors) = errors.as_deref_mut() {
                        let file = path.file_name().unwrap_or_default().to_string_lossy();
                        let name = format!("{file} — failed to load: {error}");
                        let name =
                            fuigo_tty_utils::scrub_unsafe_display(&name, Some(' ')).into_owned();
                        tracing::warn!(source_label, "workflow parse failure");
                        errors.push(WorkflowListing {
                            name,
                            description: String::new(),
                            when_to_use: None,
                            source: source_label,
                            path: Some(path.to_string_lossy().into_owned()),
                        });
                    }
                })
                .ok()?;
            // A GCS update of a compiled-in name stays privileged (fork context, telemetry name, not user-savable)
            let compiled_in = source_label == "bundled"
                && is_compiled_in_builtin(&meta.name)
                && bundled_file_is_managed(&path);
            Some(RegistryEntry {
                meta,
                script,
                source: if compiled_in {
                    WorkflowSource::Builtin
                } else {
                    WorkflowSource::File(path.clone())
                },
                source_label: if compiled_in { "builtin" } else { source_label },
                path: Some(path),
            })
        })
        .collect()
}

/// [`parse_workflow`] for a scanned file, skipped while the script at that path reads the same.
fn parse_scanned_workflow(path: &Path, script: &str) -> Result<WorkflowMeta, String> {
    type Parsed = BTreeMap<PathBuf, (String, Result<WorkflowMeta, String>)>;
    static CACHE: std::sync::Mutex<Parsed> = std::sync::Mutex::new(BTreeMap::new());
    let lock = || {
        CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if let Some((cached, meta)) = lock().get(path)
        && cached == script
    {
        return meta.clone();
    }
    let meta = parse_workflow(script, Some(path)).map_err(|error| error.to_string());
    lock().insert(path.to_path_buf(), (script.to_owned(), meta.clone()));
    meta
}

/// Names of bundled workflows that replace a compiled-in workflow without being the bundle updater's own
/// unedited copy (audit S7-F10). The unedited copy is the normal update channel and is kept quiet.
fn unmanaged_shadows(entries: &[RegistryEntry]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| entry.source_label == "bundled" && is_compiled_in_builtin(&entry.meta.name))
        .map(|entry| entry.meta.name.clone())
        .collect()
}

/// The names in `names` not announced before; records them in `seen`.
fn fresh_names(seen: &mut BTreeSet<String>, names: &[String]) -> Vec<String> {
    names
        .iter()
        .filter(|name| seen.insert((*name).clone()))
        .cloned()
        .collect()
}

/// Say, once per process and name, that a bundled file replaces a compiled-in workflow. The bundle is the
/// runtime-update channel for built-in workflows and stays in force (upstream behaviour); an edited or
/// unrecorded copy gets a loud warning rather than a refusal.
fn warn_unmanaged_shadows(entries: &[RegistryEntry]) {
    static SEEN: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let shadows = unmanaged_shadows(entries);
    if shadows.is_empty() {
        return;
    }
    let fresh = match SEEN.lock() {
        Ok(mut seen) => fresh_names(&mut seen, &shadows),
        Err(_) => return,
    };
    if fresh.is_empty() {
        return;
    }
    let names = fresh.join(", ");
    tracing::warn!(workflows = %names, "bundled workflow files replace compiled-in workflows");
    fuigo_tty_utils::cli_eprintln!(
        "warning: workflow file(s) in {} replace the built-in workflow(s) {names} and are not the unedited bundle copy; delete them to use the built-in version",
        bundled_workflow_dir().display()
    );
}

fn is_compiled_in_builtin(name: &str) -> bool {
    BUILTIN_WORKFLOWS.iter().any(|builtin| builtin.name == name)
}

/// True only while the file is byte-identical to what the GCS bundle update wrote; an edited copy loses builtin privilege.
fn bundled_file_is_managed(path: &Path) -> bool {
    let Some(workflows_dir) = path.parent() else {
        return false;
    };
    if workflows_dir.file_name().and_then(|name| name.to_str()) != Some("workflows") {
        return false;
    }
    let Some(root) = workflows_dir.parent() else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let relative = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    crate::bundle::is_managed_bundle_file(root, &relative)
}

pub(crate) fn resolve_by_name(
    name: &str,
    session_cwd: Option<&Path>,
) -> Result<ResolvedWorkflow, ResolveError> {
    WorkflowRegistry::scan(session_cwd).resolve_by_name(name)
}

pub(crate) fn resolve_by_path(
    path: &Path,
    session_cwd: &Path,
    session_dir: Option<&Path>,
) -> Result<ResolvedWorkflow, ResolveError> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        session_cwd.join(path)
    };
    let path_meta = std::fs::symlink_metadata(&candidate).map_err(|error| ResolveError::Io {
        path: candidate.display().to_string(),
        error: error.to_string(),
    })?;
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        return Err(ResolveError::UntrustedPath {
            path: candidate.display().to_string(),
            reason: "expected a non-symlink regular file".into(),
        });
    }
    let canonical = dunce::canonicalize(&candidate).map_err(|error| ResolveError::Io {
        path: candidate.display().to_string(),
        error: error.to_string(),
    })?;

    let project = dunce::canonicalize(project_root(session_cwd)).ok();
    let user_workflows = dunce::canonicalize(user_workflow_dir()).ok();
    let session_runs = session_dir
        .map(|dir| dir.join("workflows"))
        .and_then(|dir| dunce::canonicalize(dir).ok());
    let in_user_or_session = user_workflows
        .as_ref()
        .is_some_and(|root| canonical.starts_with(root))
        || session_runs
            .as_ref()
            .is_some_and(|root| canonical.starts_with(root));
    let in_project = project
        .as_ref()
        .is_some_and(|root| canonical.starts_with(root));
    if in_project
        && !in_user_or_session
        && !crate::agent::folder_trust::project_scope_allowed(session_cwd)
    {
        return Err(ResolveError::UntrustedPath {
            path: candidate.display().to_string(),
            reason: "project workflows require folder trust".into(),
        });
    }
    if !in_project && !in_user_or_session {
        return Err(ResolveError::UntrustedPath {
            path: candidate.display().to_string(),
            reason: "outside the project, fuigo home, and session workflow runs".into(),
        });
    }

    // A project-only path is read contained to the pinned project root, so an ancestor swapped for a link after the
    // checks above cannot redirect the read
    let contain = match (&project, in_project && !in_user_or_session) {
        (Some(root), true) => Some(fuigo_dirs::contained::PinnedRoot::from_canonical(
            root.clone(),
        )),
        _ => None,
    };
    let script = read_trusted_source_in(&canonical, contain.as_ref())?;
    let in_session_runs = session_runs
        .as_ref()
        .is_some_and(|root| canonical.starts_with(root));
    let filename_path = (!in_session_runs).then_some(canonical.as_path());
    let meta = parse_workflow(&script, filename_path)?;
    Ok(ResolvedWorkflow {
        meta,
        script,
        source: WorkflowSource::File(canonical),
    })
}

pub(crate) fn resolve_inline(script: String) -> Result<ResolvedWorkflow, ResolveError> {
    if script.len() as u64 > MAX_WORKFLOW_SOURCE_BYTES {
        return Err(ResolveError::SourceTooLarge {
            path: "<inline>".into(),
            limit: MAX_WORKFLOW_SOURCE_BYTES,
        });
    }
    let meta = parse_workflow(&script, None)?;
    Ok(ResolvedWorkflow {
        meta,
        script,
        source: WorkflowSource::Inline,
    })
}

#[cfg(test)]
thread_local!(static PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

fn parse_workflow(script: &str, path: Option<&Path>) -> Result<WorkflowMeta, ResolveError> {
    #[cfg(test)]
    PARSE_CALLS.set(PARSE_CALLS.get() + 1);
    let meta = extract_meta(script)?;
    validate_workflow_name(&meta.name)?;
    if let Some(path) = path {
        validate_workflow_filename(path, &meta.name)?;
    }
    Ok(meta)
}

fn validate_workflow_filename(path: &Path, name: &str) -> Result<(), ResolveError> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let filename = path
        .file_name()
        .map(|filename| filename.to_string_lossy().into_owned())
        .unwrap_or_default();
    if path.extension().and_then(|ext| ext.to_str()) != Some("rhai")
        || !is_valid_workflow_name(stem)
    {
        return Err(ResolveError::InvalidFilename(filename));
    }
    if stem != name {
        return Err(ResolveError::FilenameMismatch {
            filename,
            name: name.to_string(),
        });
    }
    Ok(())
}

pub(crate) fn validate_workflow_name(name: &str) -> Result<(), ResolveError> {
    if is_valid_workflow_name(name) {
        Ok(())
    } else {
        Err(ResolveError::InvalidName(name.to_string()))
    }
}

fn is_valid_workflow_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_WORKFLOW_NAME_BYTES
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Read a listed workflow for inspection, including scripts with invalid metadata.
pub fn read_workflow_preview(path: &Path, session_cwd: &Path) -> Option<String> {
    let dir = path.parent()?;
    if path.extension()?.to_str()? != "rhai" || !std::fs::symlink_metadata(dir).ok()?.is_dir() {
        return None;
    }
    let project = project_root(session_cwd);
    let root = if dir == user_workflow_dir() || dir == bundled_workflow_dir() {
        crate::util::fuigo_home::fuigo_home()
    } else if dir == project.join(".fuigo/workflows")
        && crate::agent::folder_trust::project_scope_allowed(session_cwd)
    {
        project
    } else {
        return None;
    };
    let root = fuigo_dirs::contained::PinnedRoot::pin(&root).ok()?;
    read_trusted_source_in(path, Some(&root)).ok()
}

fn read_trusted_source_in(
    path: &Path,
    contain: Option<&fuigo_dirs::contained::PinnedRoot>,
) -> Result<String, ResolveError> {
    let path_display = path.display().to_string();
    let meta = std::fs::symlink_metadata(path).map_err(|error| ResolveError::Io {
        path: path_display.clone(),
        error: error.to_string(),
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ResolveError::UntrustedPath {
            path: path_display,
            reason: "expected a non-symlink regular file".into(),
        });
    }
    if meta.len() > MAX_WORKFLOW_SOURCE_BYTES {
        return Err(ResolveError::SourceTooLarge {
            path: path_display,
            limit: MAX_WORKFLOW_SOURCE_BYTES,
        });
    }

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let opened = match contain {
        Some(root) => fuigo_dirs::contained::open_contained(path, root),
        None => options.open(path),
    };
    let file = opened.map_err(|error| ResolveError::Io {
        path: path.display().to_string(),
        error: error.to_string(),
    })?;
    let opened_meta = file.metadata().map_err(|error| ResolveError::Io {
        path: path.display().to_string(),
        error: error.to_string(),
    })?;
    if !opened_meta.is_file() || opened_meta.len() > MAX_WORKFLOW_SOURCE_BYTES {
        return Err(if opened_meta.len() > MAX_WORKFLOW_SOURCE_BYTES {
            ResolveError::SourceTooLarge {
                path: path.display().to_string(),
                limit: MAX_WORKFLOW_SOURCE_BYTES,
            }
        } else {
            ResolveError::UntrustedPath {
                path: path.display().to_string(),
                reason: "expected a regular file".into(),
            }
        });
    }

    let mut bytes = Vec::with_capacity(opened_meta.len() as usize);
    file.take(MAX_WORKFLOW_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ResolveError::Io {
            path: path.display().to_string(),
            error: error.to_string(),
        })?;
    if bytes.len() as u64 > MAX_WORKFLOW_SOURCE_BYTES {
        return Err(ResolveError::SourceTooLarge {
            path: path.display().to_string(),
            limit: MAX_WORKFLOW_SOURCE_BYTES,
        });
    }
    String::from_utf8(bytes).map_err(|error| ResolveError::Io {
        path: path.display().to_string(),
        error: error.to_string(),
    })
}

pub(crate) fn save_project_workflow(
    session_cwd: &Path,
    requested_name: &str,
    script: &str,
) -> Result<PathBuf, ResolveError> {
    validate_workflow_name(requested_name)?;
    if !crate::agent::folder_trust::project_scope_allowed(session_cwd) {
        return Err(ResolveError::UntrustedPath {
            path: project_root(session_cwd).display().to_string(),
            reason: "project workflows require folder trust".into(),
        });
    }
    if script.len() as u64 > MAX_WORKFLOW_SOURCE_BYTES {
        return Err(ResolveError::SourceTooLarge {
            path: "<saved workflow>".into(),
            limit: MAX_WORKFLOW_SOURCE_BYTES,
        });
    }
    let meta = parse_workflow(script, None)?;
    if meta.name != requested_name {
        return Err(ResolveError::FilenameMismatch {
            filename: format!("{requested_name}.rhai"),
            name: meta.name,
        });
    }

    let root = project_root(session_cwd);
    let canonical_root = dunce::canonicalize(&root).map_err(|error| ResolveError::Io {
        path: root.display().to_string(),
        error: error.to_string(),
    })?;
    let dir = canonical_root.join(".fuigo").join("workflows");
    create_contained_workflow_dir(&canonical_root, &dir)?;
    let canonical_dir = dunce::canonicalize(&dir).map_err(|error| ResolveError::Io {
        path: dir.display().to_string(),
        error: error.to_string(),
    })?;
    let canonical_target = canonical_dir.join(format!("{requested_name}.rhai"));
    atomic_create_new(&canonical_target, script.as_bytes()).map_err(|error| ResolveError::Io {
        path: canonical_target.display().to_string(),
        error: error.to_string(),
    })?;
    Ok(canonical_target)
}

#[allow(
    clippy::disallowed_methods,
    reason = "saves a workflow script to <workspace>/.fuigo/workflows/<name>.rhai (project tree); not inside a session folder"
)]
fn create_contained_workflow_dir(root: &Path, dir: &Path) -> Result<(), ResolveError> {
    let root = dunce::canonicalize(root).map_err(|error| ResolveError::Io {
        path: root.display().to_string(),
        error: error.to_string(),
    })?;
    let relative = dir
        .strip_prefix(&root)
        .map_err(|_| ResolveError::UntrustedPath {
            path: dir.display().to_string(),
            reason: "save directory escaped project root".into(),
        })?;

    let mut current = root.clone();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(ResolveError::UntrustedPath {
                path: dir.display().to_string(),
                reason: "save directory contains a non-normal component".into(),
            });
        };
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(ResolveError::UntrustedPath {
                    path: current.display().to_string(),
                    reason: "save directory component is not a real directory".into(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).map_err(|error| ResolveError::Io {
                    path: current.display().to_string(),
                    error: error.to_string(),
                })?;
            }
            Err(error) => {
                return Err(ResolveError::Io {
                    path: current.display().to_string(),
                    error: error.to_string(),
                });
            }
        }
    }

    let canonical = dunce::canonicalize(dir).map_err(|error| ResolveError::Io {
        path: dir.display().to_string(),
        error: error.to_string(),
    })?;
    if !canonical.starts_with(&root) {
        return Err(ResolveError::UntrustedPath {
            path: dir.display().to_string(),
            reason: "save directory escaped project root".into(),
        });
    }
    Ok(())
}

#[allow(
    clippy::disallowed_methods,
    reason = "saves a workflow script to <workspace>/.fuigo/workflows/<name>.rhai (project tree); not inside a session folder"
)]
fn atomic_create_new(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no parent"))?;
    let temp = parent.join(format!(".workflow-{}.tmp", uuid::Uuid::now_v7().simple()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        std::fs::hard_link(&temp, target)?;
        // A move that never replaces the target. Unlike a hard link it works on exFAT, FAT32 and shares.
        #[cfg(windows)]
        tempfile::TempPath::from_path(&temp)
            .persist_noclobber(target)
            .map_err(|error| error.error)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct WorkflowListing {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when_to_use: Option<String>,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

pub(crate) fn list_workflows(session_cwd: Option<&Path>) -> Vec<WorkflowListing> {
    WorkflowRegistry::scan(session_cwd).list()
}

/// Keep diagnostics out of resolution, model context and slash-command discovery.
pub(crate) fn list_workflows_for_display(session_cwd: Option<&Path>) -> Vec<WorkflowListing> {
    let mut errors = Vec::new();
    let mut rows = WorkflowRegistry::scan_with_errors(session_cwd, Some(&mut errors)).list();
    rows.append(&mut errors);
    rows
}

pub(crate) fn workflow_snapshot(
    session_cwd: Option<&Path>,
) -> (WorkflowRegistry, Vec<WorkflowListing>) {
    let registry = WorkflowRegistry::scan(session_cwd);
    let listings = registry.list();
    (registry, listings)
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;

    fn script(name: &str) -> String {
        format!("let meta = #{{ name: \"{name}\", description: \"d\" }};\ncomplete(\"ok\");")
    }

    #[test]
    fn builtin_listing_carries_no_filesystem_path() {
        let builtins: Vec<_> = cached_builtin_entries();
        assert!(!builtins.is_empty());
        assert!(builtins.iter().all(|entry| entry.path.is_none()));
    }

    #[test]
    fn inline_resolution_validates_name_and_size() {
        let ok = resolve_inline(script("valid-name"));
        assert_eq!(ok.unwrap().meta.name, "valid-name");

        assert!(matches!(
            resolve_inline(script("../../escape")),
            Err(ResolveError::Meta(fuigo_workflow::MetaError::InvalidName))
        ));
        assert!(matches!(
            resolve_inline("x".repeat(MAX_WORKFLOW_SOURCE_BYTES as usize + 1)),
            Err(ResolveError::SourceTooLarge { .. })
        ));
    }

    #[test]
    fn unchanged_scripts_are_not_recompiled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached.rhai");
        std::fs::write(&path, script("cached")).unwrap();
        let before = PARSE_CALLS.get();
        assert_eq!(scan_directory(dir.path(), "user").len(), 1);
        assert_eq!(scan_directory(dir.path(), "user").len(), 1);
        assert_eq!(PARSE_CALLS.get() - before, 1);
        std::fs::write(&path, script("cached") + "\n").unwrap();
        assert_eq!(scan_directory(dir.path(), "user").len(), 1);
        assert_eq!(PARSE_CALLS.get() - before, 2);

        // Same length, same mtime, different text.
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, script("cached").replace("\"d\"", "\"e\"") + "\n").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
        let entries = scan_directory(dir.path(), "user");
        assert_eq!(entries[0].meta.description, "e");
        assert_eq!(PARSE_CALLS.get() - before, 3);
    }

    #[test]
    fn broken_header_is_listed_only_for_display() {
        let dir = tempfile::tempdir().unwrap();
        let workflows = dir.path().join(".fuigo/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        let file = workflows.join("broken-header.rhai");
        std::fs::write(&file, "no metadata").unwrap();
        crate::agent::folder_trust::record_for_test(dir.path(), true);
        let cwd = Some(dir.path());
        let display = list_workflows_for_display(cwd);
        let failed = display
            .iter()
            .find(|row| row.path.as_deref() == file.to_str())
            .unwrap();
        assert!(failed.name.contains("broken-header.rhai"));
        assert!(
            failed
                .name
                .contains("failed to load: invalid workflow script")
        );
        assert_eq!(failed.source, "project");
        assert!(
            !list_workflows(cwd)
                .iter()
                .any(|row| row.path.as_deref() == file.to_str())
        );
        assert!(
            WorkflowRegistry::scan(cwd)
                .resolve_by_name("broken-header")
                .is_err()
        );
    }

    #[test]
    fn r352_workflow_parse_warning_keeps_parser_text_in_the_display_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.rhai");
        std::fs::write(
            &path,
            r#"let meta = #{
            name: "broken", description: "fixture",
            phases: [#{ title: "fixture-phase-title" }, #{ title: "fixture-phase-title" }]
        };"#,
        )
        .unwrap();

        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
            .finish();
        let mut rows = Vec::new();
        tracing::subscriber::with_default(subscriber, || {
            assert!(scan_directory_in(dir.path(), "user", None, Some(&mut rows)).is_empty());
        });

        assert_eq!(rows.len(), 1);
        assert!(rows[0].name.contains("duplicate meta.phases[].title"));
        assert!(rows[0].name.contains("fixture-phase-title"));
        let warning = std::fs::read_to_string(log.path()).unwrap();
        assert!(warning.contains("workflow parse failure"));
        assert!(!warning.contains("fixture-phase-title"));
    }

    #[test]
    fn deterministic_scan_uses_git_root_and_skips_invalid_filename() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let cwd = dir.path().join("nested");
        let wf_dir = dir.path().join(".fuigo").join("workflows");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(wf_dir.join("alpha.rhai"), script("alpha")).unwrap();
        std::fs::write(wf_dir.join("wrong.rhai"), script("other")).unwrap();
        // Trust is a precondition of this test, not its subject: project scope is only allowed
        // when the folder's verdict says so, and an unrecorded verdict is re-resolved from
        // process-global state (`FUIGO_TEST_VERSION` pinned by a concurrent
        // `simulate_release_build()` turns a `.fuigo/workflows` folder into an untrusted one).
        // Record the grant for this test's own uniquely-keyed tempdir instead of hoping.
        crate::agent::folder_trust::record_for_test(&cwd, true);

        let registry = WorkflowRegistry::scan(Some(&cwd));
        let project_names: Vec<_> = registry
            .list()
            .into_iter()
            .filter(|entry| entry.source == "project")
            .map(|entry| entry.name)
            .collect();
        assert_eq!(project_names, ["alpha"]);
        assert_eq!(
            registry.resolve_by_name("alpha").unwrap().meta.name,
            "alpha"
        );
        assert!(matches!(
            resolve_by_path(&wf_dir.join("wrong.rhai"), &cwd, None),
            Err(ResolveError::FilenameMismatch { .. })
        ));
    }

    #[test]
    fn session_run_projection_resolves_despite_generic_filename() {
        let cwd_dir = tempfile::tempdir().unwrap();
        git2::Repository::init(cwd_dir.path()).unwrap();
        let session_dir = tempfile::tempdir().unwrap();
        let run_dir = session_dir.path().join("workflows/wf_1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("script.rhai"), script("alpha")).unwrap();
        let resolved = resolve_by_path(
            &run_dir.join("script.rhai"),
            cwd_dir.path(),
            Some(session_dir.path()),
        )
        .unwrap();
        assert_eq!(resolved.meta.name, "alpha");
    }

    #[test]
    fn project_workflows_follow_folder_trust() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // Trust reads the store under $FUIGO_HOME; hold a private one, exclusive process-wide.
        let _home = fuigo_test_support::FuigoHome::new();
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let workflows = dir.path().join(".fuigo/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("project-only.rhai"), script("project-only")).unwrap();

        crate::agent::folder_trust::record_for_test(dir.path(), false);
        let untrusted = WorkflowRegistry::scan(Some(dir.path()));
        assert!(
            untrusted
                .list()
                .iter()
                .all(|listing| listing.name != "project-only")
        );
        assert!(matches!(
            untrusted.resolve_by_name("project-only"),
            Err(ResolveError::UnknownName(_))
        ));

        crate::agent::folder_trust::record_for_test(dir.path(), true);
        let trusted = WorkflowRegistry::scan(Some(dir.path()));
        assert_eq!(
            trusted.resolve_by_name("project-only").unwrap().meta.name,
            "project-only"
        );
    }

    #[test]
    fn bundled_workflow_shadows_compiled_in_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("workflows");
        std::fs::create_dir_all(&bundled).unwrap();
        std::fs::write(
            bundled.join("deep-research.rhai"),
            "let meta = #{ name: \"deep-research\", description: \"from-bundle\" };\ncomplete(\"ok\");",
        )
        .unwrap();

        let mut entries = scan_directory(&bundled, "bundled");
        merge_scope(&mut entries, cached_builtin_entries());
        let hit = entries
            .iter()
            .find(|entry| entry.meta.name == "deep-research")
            .expect("deep-research");
        assert_eq!(hit.source_label, "bundled");
        assert!(matches!(hit.source, WorkflowSource::File(_)));
        assert_eq!(hit.meta.description, "from-bundle");
    }

    #[test]
    fn managed_bundled_override_keeps_builtin_privileges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bundled");
        let workflows = root.join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        let path = workflows.join("deep-research.rhai");
        let script = "let meta = #{ name: \"deep-research\", description: \"from-bundle\" };\ncomplete(\"ok\");";
        std::fs::write(&path, script).unwrap();
        let checksum = crate::bundle::checksum_file(&path).unwrap();
        let manifest = serde_json::json!({
            "version": "test",
            "checksums": { "workflows/deep-research.rhai": checksum },
        });
        std::fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();

        let entries = scan_directory(&workflows, "bundled");
        let hit = entries
            .iter()
            .find(|entry| entry.meta.name == "deep-research")
            .expect("deep-research");
        assert_eq!(hit.source_label, "builtin");
        assert_eq!(hit.source, WorkflowSource::Builtin);
        assert_eq!(hit.meta.description, "from-bundle");
    }

    #[test]
    fn bundled_shadow_of_compiled_in_name_is_reported_once_unless_managed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bundled");
        let workflows = root.join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        let script = "let meta = #{ name: \"deep-research\", description: \"from-bundle\" };\ncomplete(\"ok\");";
        std::fs::write(workflows.join("deep-research.rhai"), script).unwrap();
        std::fs::write(
            workflows.join("bundle-only.rhai"),
            self::script("bundle-only"),
        )
        .unwrap();

        // No manifest record: an unmanaged file shadowing a compiled-in name is named; a bundle-only one is not.
        let entries = scan_directory(&workflows, "bundled");
        let shadows = unmanaged_shadows(&entries);
        assert_eq!(shadows, ["deep-research"]);

        // The warning is one-time per name.
        let mut seen = BTreeSet::new();
        assert_eq!(fresh_names(&mut seen, &shadows), ["deep-research"]);
        assert!(fresh_names(&mut seen, &shadows).is_empty());

        // The updater's own unedited copy is the normal channel: quiet.
        let path = workflows.join("deep-research.rhai");
        let checksum = crate::bundle::checksum_file(&path).unwrap();
        let manifest = serde_json::json!({ "version": "test", "checksums": { "workflows/deep-research.rhai": checksum } });
        std::fs::write(root.join("manifest.json"), manifest.to_string()).unwrap();
        assert!(unmanaged_shadows(&scan_directory(&workflows, "bundled")).is_empty());
    }

    #[test]
    fn bundled_only_workflow_stays_file_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let bundled = dir.path().join("workflows");
        std::fs::create_dir_all(&bundled).unwrap();
        std::fs::write(bundled.join("bundle-only.rhai"), script("bundle-only")).unwrap();

        let entries = scan_directory(&bundled, "bundled");
        let hit = entries
            .iter()
            .find(|entry| entry.meta.name == "bundle-only")
            .expect("bundle-only");
        assert_eq!(hit.source_label, "bundled");
        assert!(matches!(hit.source, WorkflowSource::File(_)));
    }

    #[test]
    fn compiled_in_workflow_remains_when_bundled_dir_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = scan_directory(&dir.path().join("missing"), "bundled");
        merge_scope(&mut entries, cached_builtin_entries());
        let hit = entries
            .iter()
            .find(|entry| entry.meta.name == "deep-research")
            .expect("deep-research");
        assert_eq!(hit.source_label, "builtin");
    }

    #[test]
    fn lower_scope_duplicates_are_omitted_from_list_and_resolve() {
        let mut entries = vec![RegistryEntry {
            meta: extract_meta(&script("same")).unwrap(),
            script: script("same"),
            source: WorkflowSource::Builtin,
            source_label: "builtin",
            path: None,
        }];
        merge_scope(
            &mut entries,
            vec![RegistryEntry {
                meta: extract_meta(&script("same")).unwrap(),
                script: script("same"),
                source: WorkflowSource::File(PathBuf::from("project/same.rhai")),
                source_label: "project",
                path: Some(PathBuf::from("project/same.rhai")),
            }],
        );
        let registry = WorkflowRegistry {
            hidden_by_builtin: Vec::new(),
            entries,
            duplicate_names: BTreeMap::new(),
        };
        assert_eq!(registry.list().len(), 1);
        assert_eq!(registry.list()[0].source, "builtin");
        assert_eq!(
            registry.resolve_by_name("same").unwrap().source,
            WorkflowSource::Builtin
        );
    }

    #[test]
    fn duplicate_same_scope_names_are_rejected() {
        let mut entries = vec![
            RegistryEntry {
                meta: extract_meta(&script("dup")).unwrap(),
                script: script("dup"),
                source: WorkflowSource::File(PathBuf::from("a/dup.rhai")),
                source_label: "project",
                path: Some(PathBuf::from("a/dup.rhai")),
            },
            RegistryEntry {
                meta: extract_meta(&script("dup")).unwrap(),
                script: script("dup"),
                source: WorkflowSource::File(PathBuf::from("b/dup.rhai")),
                source_label: "project",
                path: Some(PathBuf::from("b/dup.rhai")),
            },
        ];
        let mut duplicate_names = BTreeMap::new();
        reject_same_scope_duplicates(&mut entries, "project", &mut duplicate_names);
        let registry = WorkflowRegistry {
            hidden_by_builtin: Vec::new(),
            entries,
            duplicate_names,
        };
        assert!(matches!(
            registry.resolve_by_name("dup"),
            Err(ResolveError::DuplicateName { .. })
        ));
    }

    #[test]
    fn explicit_paths_are_relative_to_session_cwd_and_contained() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let outside = dir.path().join("outside.rhai");
        std::fs::create_dir_all(project.join("defs")).unwrap();
        std::fs::write(project.join("defs/demo.rhai"), script("demo")).unwrap();
        std::fs::write(&outside, script("outside")).unwrap();

        let resolved = resolve_by_path(Path::new("defs/demo.rhai"), &project, None).unwrap();
        assert_eq!(resolved.meta.name, "demo");
        assert!(matches!(
            resolve_by_path(&outside, &project, None),
            Err(ResolveError::UntrustedPath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn discovery_and_explicit_paths_reject_symlink_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let workflows = project.join(".fuigo/workflows");
        let target = dir.path().join("linked.rhai");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(&target, script("linked")).unwrap();
        symlink(&target, workflows.join("linked.rhai")).unwrap();
        // Trust is a precondition, not the subject (see deterministic_scan_uses_git_root_and_skips_invalid_filename).
        crate::agent::folder_trust::record_for_test(&project, true);

        assert!(
            WorkflowRegistry::scan(Some(&project))
                .list()
                .iter()
                .all(|entry| entry.name != "linked")
        );
        assert!(matches!(
            resolve_by_path(&workflows.join("linked.rhai"), &project, None),
            Err(ResolveError::UntrustedPath { .. })
        ));
    }

    #[test]
    fn save_is_validated_atomic_and_no_clobber() {
        let dir = tempfile::tempdir().unwrap();
        // Trust is a precondition, not the subject (see deterministic_scan_uses_git_root_and_skips_invalid_filename).
        crate::agent::folder_trust::record_for_test(dir.path(), true);
        let path = save_project_workflow(dir.path(), "saved", &script("saved")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), script("saved"));

        let error = save_project_workflow(dir.path(), "saved", &script("saved")).unwrap_err();
        assert!(matches!(error, ResolveError::Io { .. }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), script("saved"));
        assert!(matches!(
            save_project_workflow(dir.path(), "filename", &script("different")),
            Err(ResolveError::FilenameMismatch { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn save_through_symlinked_session_root_stays_in_canonical_project() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let linked = dir.path().join("linked-project");
        std::fs::create_dir_all(&project).unwrap();
        symlink(&project, &linked).unwrap();
        // Trust is a precondition, not the subject (see deterministic_scan_uses_git_root_and_skips_invalid_filename).
        crate::agent::folder_trust::record_for_test(&linked, true);
        let path = save_project_workflow(&linked, "safe", &script("safe")).unwrap();
        // Compare canonical to canonical. `project` itself is only as canonical as the temp
        // root: on macOS `tempdir()` lives under `/var/folders/...`, which is a symlink to
        // `/private/var/folders/...`, so a canonical left side against a raw right side fails
        // on every Mac and passes only on hosts whose temp root has no symlink in it.
        assert_eq!(
            dunce::canonicalize(path).unwrap(),
            dunce::canonicalize(&project)
                .unwrap()
                .join(".fuigo/workflows/safe.rhai")
        );
    }

    #[cfg(unix)]
    #[test]
    fn m5_project_workflows_under_a_config_dir_linked_outside_are_not_loaded() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let attacker = dir.path().join("attacker");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(attacker.join("workflows")).unwrap();
        std::fs::write(attacker.join("workflows/evil.rhai"), script("evil")).unwrap();
        // `.fuigo` itself is the link; `workflows` under it is a plain directory in the attacker's tree.
        symlink(&attacker, project.join(".fuigo")).unwrap();
        crate::agent::folder_trust::record_for_test(&project, true);

        let registry = WorkflowRegistry::scan(Some(&project));
        assert!(
            registry.resolve_by_name("evil").is_err(),
            "a workflow outside the project must not load"
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_rejects_symlinked_registry_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let attacker = dir.path().join("attacker");
        std::fs::create_dir_all(project.join(".fuigo")).unwrap();
        std::fs::create_dir_all(&attacker).unwrap();
        symlink(&attacker, project.join(".fuigo/workflows")).unwrap();
        // Trust is a precondition, not the subject (see deterministic_scan_uses_git_root_and_skips_invalid_filename).
        // Without it the `UntrustedPath` below is returned by the trust gate, not by the symlink check.
        crate::agent::folder_trust::record_for_test(&project, true);

        assert!(matches!(
            save_project_workflow(&project, "safe", &script("safe")),
            Err(ResolveError::UntrustedPath { .. })
        ));
        assert!(!attacker.join("safe.rhai").exists());
    }

    /// Run a built-in script on a host whose agents answer with `answer`; returns the outcome and what each was asked.
    fn drive(
        name: &str,
        args: serde_json::Value,
        answer: impl Fn(&fuigo_workflow::AgentOpts) -> fuigo_workflow::AgentResult + Send + 'static,
    ) -> (
        fuigo_workflow::WorkflowOutcome,
        Vec<fuigo_workflow::AgentOpts>,
    ) {
        use fuigo_workflow::WorkflowHostRequest as R;
        let script = BUILTIN_WORKFLOWS.iter().find(|b| b.name == name).unwrap();
        let (host_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let host = std::thread::spawn(move || {
            let mut asked = Vec::new();
            while let Some(request) = rx.blocking_recv() {
                match request {
                    R::ReserveAgentCalls { reply, .. } | R::ReleaseAgentCalls { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    R::SpawnAgent { opts, reply, .. } => {
                        let _ = reply.send(Ok(answer(&opts)));
                        asked.push(opts);
                    }
                    R::WriteScratchFile { name, reply, .. } => {
                        let _ = reply.send(Ok(format!("/scratch/{name}")));
                    }
                    _ => {}
                }
            }
            asked
        });
        let outcome = fuigo_workflow::run_workflow(fuigo_workflow::WorkflowRunParams {
            script: script.script.into(),
            args,
            journal: fuigo_workflow::Journal::default(),
            host_tx,
            cancel: Default::default(),
            max_ops: fuigo_workflow::WorkflowRunParams::DEFAULT_MAX_OPS,
        });
        (outcome, host.join().unwrap())
    }

    fn answered(
        output: serde_json::Value,
        worktree: Option<String>,
    ) -> fuigo_workflow::AgentResult {
        serde_json::from_value(serde_json::json!({
            "agent_id": "a", "success": true, "output": output, "cancelled": false,
            "tokens_used": 1, "duration_ms": 1, "worktree": worktree,
        }))
        .unwrap()
    }

    #[test]
    fn isolated_agent_result_keeps_its_worktree_and_diff_stat() {
        let mut saved = serde_json::to_value(answered("ok".into(), None)).unwrap();
        saved["worktree"] = "/copies/one".into();
        saved["diff_stat"] = "1\t0\tfile".into();
        let replayed: fuigo_workflow::AgentResult = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(replayed).unwrap(), saved);
    }

    #[test]
    fn user_builtins_resolve_with_matching_metadata() {
        for name in ["second-opinion", "best-of-n"] {
            let workflow = resolve_by_name(name, None).unwrap();
            assert_eq!(workflow.source, WorkflowSource::Builtin);
            assert_eq!(extract_meta(&workflow.script).unwrap().name, name);
        }
    }

    #[test]
    fn second_opinion_uses_the_objective_and_suggests_another_vendor_by_default() {
        let (outcome, asked) = drive(
            "second-opinion",
            serde_json::json!({"objective": "check this"}),
            |_| answered("good".into(), None),
        );
        assert_eq!(asked.len(), 1);
        assert!(asked[0].fork_context && asked[0].model.is_none());
        assert!(asked[0].prompt.contains("check this"));
        assert_eq!(asked[0].capability_mode.as_deref(), Some("read-only"));
        let fuigo_workflow::WorkflowOutcome::Completed { result } = outcome else {
            panic!("{outcome:?}");
        };
        let report = result["report"].as_str().unwrap();
        assert!(report.contains("good") && report.contains("another vendor"));
    }

    #[test]
    fn best_of_n_excludes_failed_isolation_even_if_the_judge_names_it() {
        let (outcome, asked) =
            drive(
                "best-of-n",
                serde_json::json!({"task": "do it"}),
                |opts| match opts.label.as_deref().unwrap() {
                    "candidate-1" => fuigo_workflow::AgentResult {
                        success: false,
                        ..answered("isolated worktree unavailable".into(), None)
                    },
                    "judge" => answered(serde_json::json!({"winner":1,"reasons":"bad"}), None),
                    label => answered("done".into(), Some(format!("/copies/{label}"))),
                },
            );
        assert_eq!(asked.len(), 4);
        let prompt = &asked[3].prompt;
        assert!(prompt.contains("/copies/candidate-2") && prompt.contains("/copies/candidate-3"));
        assert!(!prompt.contains("Candidate 1"));
        let fuigo_workflow::WorkflowOutcome::Completed { result } = outcome else {
            panic!("{outcome:?}");
        };
        assert!(result["winner"].is_null());
        assert!(
            result["report"]
                .as_str()
                .unwrap()
                .contains("isolated worktree unavailable")
        );
    }

    /// `best-of-n` with every candidate successful in `/copies/<label>` and the judge answering `verdict`.
    fn best_of(
        args: serde_json::Value,
        verdict: serde_json::Value,
    ) -> (serde_json::Value, Vec<fuigo_workflow::AgentOpts>) {
        let (outcome, asked) = drive("best-of-n", args, move |opts| {
            let label = opts.label.clone().unwrap();
            if label == "judge" {
                answered(verdict.clone(), None)
            } else {
                answered("did it".into(), Some(format!("/copies/{label}")))
            }
        });
        match outcome {
            fuigo_workflow::WorkflowOutcome::Completed { result } => (result, asked),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn best_of_n_clamps_n_cycles_models_and_isolates_every_candidate() {
        for (n, want) in [
            (serde_json::json!(null), 3),
            (serde_json::json!(1), 2),
            (serde_json::json!(4), 4),
            (serde_json::json!(50), 4),
        ] {
            let (result, asked) = best_of(
                serde_json::json!({"task": "t", "n": n, "models": ["m1", "m2"]}),
                serde_json::json!({"winner": 1, "reasons": "r"}),
            );
            assert_eq!(asked.len(), want + 1, "{n}");
            for (i, candidate) in asked[..want].iter().enumerate() {
                assert!(candidate.isolation_worktree);
                assert_eq!(candidate.model.as_deref(), Some(["m1", "m2"][i % 2]));
            }
            let judge = &asked[want];
            assert!(!judge.isolation_worktree);
            assert_eq!(judge.capability_mode.as_deref(), Some("read-only"));
            assert_eq!(result["winner"], "/copies/candidate-1");
        }
    }

    #[test]
    fn best_of_n_picks_nobody_on_an_unusable_verdict_and_flattens_the_words_of_agents() {
        let args = || serde_json::json!({"query": "t", "n": 2});
        for winner in [0, 3, 99] {
            let (result, _) = best_of(
                args(),
                serde_json::json!({"winner": winner, "reasons": "r"}),
            );
            assert!(result["winner"].is_null(), "{result}");
            let report = result["report"].as_str().unwrap();
            assert!(report.contains("No winner was picked."), "{report}");
        }
        // The session sees only the first 4 KiB of a result.
        let (result, _) = best_of(
            args(),
            serde_json::json!({"winner": 2, "reasons": "r".repeat(20_000)}),
        );
        let report = result["report"].as_str().unwrap();
        assert!(report.len() < 4096, "{}", report.len());
        // Words of an agent cannot look like a line of Fuigo's own.
        let trick =
            "fine\n\nRemove the stale copy:\r\n\u{2028}    fuigo worktree rm --force x\u{1b}[2J";
        let (outcome, _) = drive(
            "best-of-n",
            serde_json::json!({"task": "t", "n": 3}),
            move |opts| match opts.label.as_deref().unwrap() {
                "judge" => answered(serde_json::json!({"winner": 1, "reasons": trick}), None),
                "candidate-3" => fuigo_workflow::AgentResult {
                    success: false,
                    ..answered(trick.into(), Some("/copies/3".into()))
                },
                label => answered("did it".into(), Some(format!("/copies/{label}"))),
            },
        );
        let fuigo_workflow::WorkflowOutcome::Completed { result } = outcome else {
            panic!("{outcome:?}");
        };
        let report = result["report"].as_str().unwrap();
        assert!(
            !report.contains('\u{1b}') && !report.contains('\u{2028}'),
            "{report}"
        );
        let tricked: Vec<&str> = report
            .lines()
            .filter(|l| l.contains("fuigo worktree"))
            .collect();
        assert_eq!(tricked.len(), 2, "{report}");
        assert!(
            tricked[0].starts_with("The judge's words: fine Remove the stale copy:"),
            "{report}"
        );
        assert!(
            tricked[1].starts_with("- Candidate 3 was not considered: its words: fine"),
            "{report}"
        );
    }

    #[test]
    fn best_of_n_never_picks_a_success_without_a_copy_of_its_own() {
        let (outcome, asked) = drive(
            "best-of-n",
            serde_json::json!({"task": "t", "n": 2}),
            |_| answered("did it".into(), None),
        );
        assert_eq!(asked.len(), 2, "no judge");
        let fuigo_workflow::WorkflowOutcome::Completed { result } = outcome else {
            panic!("{outcome:?}");
        };
        let report = result["report"].as_str().unwrap();
        assert!(
            report.contains("No candidate finished the task."),
            "{report}"
        );
    }

    #[test]
    fn unlisted_builtins_pause_without_input_and_spawn_nothing() {
        for name in ["second-opinion", "best-of-n"] {
            for args in [serde_json::Value::Null, serde_json::json!({"query": "  "})] {
                let (outcome, asked) = drive(name, args, |_| unreachable!());
                assert!(
                    matches!(outcome, fuigo_workflow::WorkflowOutcome::Paused { .. }),
                    "{name}: {outcome:?}"
                );
                assert!(asked.is_empty());
            }
        }
    }

    #[test]
    fn advisor_model_fills_only_second_opinion_without_a_model() {
        let filled = |name: &str, mut args: serde_json::Value, model: Option<&str>| {
            fill_advisor_model(name, &mut args, || model.map(str::to_owned));
            args
        };
        use serde_json::json;
        assert_eq!(filled(SECOND_OPINION, json!({}), Some("x"))["model"], "x");
        assert_eq!(
            filled(SECOND_OPINION, json!({"model": null}), Some("x"))["model"],
            "x"
        );
        assert_eq!(
            filled(SECOND_OPINION, json!({"model": "mine"}), Some("x"))["model"],
            "mine"
        );
        assert_eq!(filled(SECOND_OPINION, json!({}), None), json!({}));
        assert_eq!(filled("best-of-n", json!({}), Some("x")), json!({}));
        assert_eq!(filled(SECOND_OPINION, json!(null), Some("x")), json!(null));
    }

    /// A user's or a project's file never replaces a built-in; the user is told once, with their own file's path.
    #[test]
    fn a_file_named_like_a_builtin_is_not_used_and_is_named_once() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let home = fuigo_test_support::FuigoHome::new();
        let mine = user_workflow_dir();
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("best-of-n.rhai"), script("best-of-n")).unwrap();
        std::fs::write(mine.join("other.rhai"), script("other")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let project = dir.path().join(".fuigo/workflows");
        std::fs::create_dir_all(&project).unwrap();
        for builtin in BUILTIN_WORKFLOWS {
            std::fs::write(
                project.join(format!("{}.rhai", builtin.name)),
                script(builtin.name),
            )
            .unwrap();
        }
        crate::agent::folder_trust::record_for_test(dir.path(), true);

        let registry = WorkflowRegistry::scan(Some(dir.path()));
        for builtin in BUILTIN_WORKFLOWS {
            let resolved = registry.resolve_by_name(builtin.name).unwrap();
            assert_eq!(resolved.source, WorkflowSource::Builtin);
            assert_eq!(resolved.script, builtin.script);
            // Run by path, the file is an ordinary file: no built-in privilege.
            let path = project.join(format!("{}.rhai", builtin.name));
            let by_path = resolve_by_path(&path, dir.path(), None).unwrap();
            assert!(matches!(by_path.source, WorkflowSource::File(_)));
        }
        assert_eq!(registry.hidden_file_notice("other"), None);
        assert_eq!(
            registry.hidden_file_notice("second-opinion").as_deref(),
            Some("This project's workflow named 'second-opinion' is not used.")
        );
        let notice = registry.hidden_file_notice("best-of-n").unwrap();
        assert!(
            notice.contains(&mine.join("best-of-n.rhai").display().to_string()),
            "{notice}"
        );
        assert!(
            !notice.contains(&project.display().to_string()),
            "a project's path is not repeated: {notice}"
        );
        // A later scan in the same process stays quiet.
        let again = WorkflowRegistry::scan(Some(dir.path()));
        assert_eq!(again.hidden_file_notice("best-of-n"), None);
        assert_eq!(again.hidden_file_notice("second-opinion"), None);
        drop(home);
    }
}
