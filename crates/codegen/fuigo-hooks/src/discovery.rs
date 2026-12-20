use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{self, HandlerType, HookSpec};
use crate::error::HookError;
use crate::event::HookEventName;
use crate::matcher::HookMatcher;

/// The loaded set of hooks, indexed by event type for fast lookup.
///
/// This is a point-in-time snapshot.
/// Edits to hook files on disk are only picked up by new sessions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookRegistry {
    hooks: HashMap<HookEventName, Vec<HookSpec>>,
}

impl HookRegistry {
    /// Hooks registered under the exact event key.
    /// Use [`Self::hooks_for_canonical`] for dispatch.
    pub fn hooks_for(&self, event: HookEventName) -> &[HookSpec] {
        self.hooks.get(&event).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// Returns true when any enabled hook is registered for `event` or its alias spelling (reads the disabled-hooks file for non-managed specs).
    /// Managed-policy hooks always count as enabled (not user-disableable), matching `dispatcher::eligible_or_record_skip`.
    pub fn has_enabled_hooks_for_canonical(&self, event: HookEventName) -> bool {
        let canonical = event.canonical();
        if self.hooks_for(canonical).is_empty() && canonical != HookEventName::SubagentStop {
            return false;
        }
        let disabled = crate::trust::DisabledHooks::load();
        let enabled = |specs: &[HookSpec]| specs.iter().any(|s| !disabled.blocks(s));
        enabled(self.hooks_for(canonical))
            || (canonical == HookEventName::SubagentStop
                && enabled(self.hooks_for(HookEventName::SubagentEnd)))
    }

    /// Hooks for `event` plus any registered under an alias spelling (`SubagentEnd` aliases `SubagentStop`), so dispatch treats both identically.
    pub fn hooks_for_canonical(&self, event: HookEventName) -> Vec<&HookSpec> {
        let canonical = event.canonical();
        let mut out: Vec<&HookSpec> = self.hooks_for(canonical).iter().collect();
        if canonical == HookEventName::SubagentStop {
            out.extend(self.hooks_for(HookEventName::SubagentEnd));
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.values().all(|v| v.is_empty())
    }

    pub fn len(&self) -> usize {
        self.hooks.values().map(|v| v.len()).sum()
    }

    /// Add hooks from another source (a plugin, an agent). A `prompt` or `agent` hook that is already here is not added
    /// again: each run of it is paid for.
    pub fn append_specs(&mut self, specs: Vec<HookSpec>) {
        for spec in specs {
            let twin = spec.prompt.as_ref().and_then(|_| {
                let key = content_key(&spec);
                self.hooks
                    .values_mut()
                    .flatten()
                    .find(|kept| kept.prompt.is_some() && content_key(kept) == key)
            });
            match twin {
                Some(kept) => merge_duplicate(kept, spec),
                None => self.hooks.entry(spec.event).or_default().push(spec),
            }
        }
    }

    /// Flatten the registry into a spec list in [`HookEventName::ALL`] order.
    /// Rebuilding from the result is stable regardless of `HashMap` iteration.
    pub fn into_specs(self) -> Vec<HookSpec> {
        let mut hooks = self.hooks;
        let mut out = Vec::new();
        for event in HookEventName::ALL {
            if let Some(specs) = hooks.remove(event) {
                out.extend(specs);
            }
        }
        // Defensive: `ALL` covers every variant, but keep leftovers in a stable order.
        if !hooks.is_empty() {
            let mut leftover: Vec<(HookEventName, Vec<HookSpec>)> = hooks.into_iter().collect();
            // Typed order, not `Display` (which collapses SubagentStop/SubagentEnd).
            leftover.sort_by_key(|(event, _)| *event);
            for (_, specs) in leftover {
                out.extend(specs);
            }
        }
        out
    }

    pub fn remove_by_prefix(&mut self, prefix: &str) {
        for specs in self.hooks.values_mut() {
            specs.retain(|s| !s.name.starts_with(prefix));
        }
    }

    /// The `disabled-hooks` lines for every hook named `name` (one per repo for a project hook), or `name` itself when
    /// no such hook is loaded, so a disable or enable acts on exactly the hook the user picked.
    pub fn disable_keys_for_name(&self, name: &str) -> Vec<String> {
        let mut keys: Vec<String> = Vec::new();
        for spec in self.hooks.values().flatten().filter(|s| s.name == name) {
            let key = crate::trust::disable_key(spec);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if keys.is_empty() {
            keys.push(name.to_owned());
        }
        keys
    }

    pub fn all_hooks(&self) -> Vec<&HookSpec> {
        let mut all = Vec::new();
        for event in HookEventName::ALL {
            all.extend(self.hooks_for(*event));
        }
        all
    }

    /// Look up a spec by its full name, so disable/enable actions can consult its provenance before mutating disabled-hooks state.
    pub fn find_by_name(&self, name: &str) -> Option<&HookSpec> {
        self.hooks.values().flatten().find(|s| s.name == name)
    }

    /// Rebuild the `matcher` field (serde skips it) from `configured_matcher` after any wire restore.
    /// Until then a configured pattern acts as match-all.
    /// An invalid pattern can't be rejected here (the registry is live), so it installs [`HookMatcher::never`]: fail closed rather than match all.
    pub fn recompile_matchers(&mut self) {
        for specs in self.hooks.values_mut() {
            for spec in specs.iter_mut() {
                if let Some(ref pattern) = spec.configured_matcher {
                    match HookMatcher::for_event(spec.event, pattern) {
                        Ok(m) => spec.matcher = Some(m),
                        Err(e) => {
                            tracing::warn!(
                                hook = %spec.name,
                                pattern = %pattern,
                                error = %e,
                                "hooks: hook will match no tools until its matcher pattern is fixed"
                            );
                            // Fail closed: invalid matcher must not match-all.
                            spec.matcher = Some(HookMatcher::never());
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum HookSource<'a> {
    /// A JSON settings file; only its `hooks` key is used.
    SettingsFile(&'a Path),
    /// A directory of `*.json` hook files (e.g. `~/.fuigo/hooks/`).
    Directory(&'a Path),
}

/// Sources are additive; global hooks run before project.
/// An empty registry is valid.
pub fn load_hooks_from_sources(
    global_sources: &[HookSource<'_>],
    project_sources: &[HookSource<'_>],
    folder: &Path,
) -> (HookRegistry, Vec<HookError>) {
    let (specs, errors) = collect_specs_from_sources(global_sources, project_sources, folder);
    let registry = registry_from_specs_deduped(specs);
    tracing::info!(
        total_hooks = registry.len(),
        session_start = registry.hooks_for(HookEventName::SessionStart).len(),
        pre_tool = registry.hooks_for(HookEventName::PreToolUse).len(),
        post_tool = registry.hooks_for(HookEventName::PostToolUse).len(),
        session_end = registry.hooks_for(HookEventName::SessionEnd).len(),
        stop = registry.hooks_for(HookEventName::Stop).len(),
        notification = registry.hooks_for(HookEventName::Notification).len(),
        user_prompt_submit = registry.hooks_for(HookEventName::UserPromptSubmit).len(),
        subagent_start = registry.hooks_for(HookEventName::SubagentStart).len(),
        subagent_stop = registry.hooks_for(HookEventName::SubagentStop).len()
            + registry.hooks_for(HookEventName::SubagentEnd).len(),
        "hooks: discovery complete"
    );

    (registry, errors)
}

/// Load hook specs from global and project sources WITHOUT deduplicating.
/// A caller can combine them with specs from other origins (e.g. config layers) and run a single dedup pass.
/// Global specs are prefixed `global/` and project specs `project/`.
/// `folder` is the folder whose trust admitted `project_sources`; every project spec carries it ([`HookSpec::folder`]).
/// Global specs precede project specs so a later first-wins dedup keeps the global copy of an identical duplicate.
pub fn collect_specs_from_sources(
    global_sources: &[HookSource<'_>],
    project_sources: &[HookSource<'_>],
    folder: &Path,
) -> (Vec<HookSpec>, Vec<HookError>) {
    tracing::debug!(
        global_sources = global_sources.len(),
        project_sources = project_sources.len(),
        "hooks: starting discovery"
    );

    let mut all_specs = Vec::new();
    let mut all_errors = Vec::new();

    for source in global_sources {
        let (mut specs, errors) = load_from_source(source, true);
        for spec in &mut specs {
            spec.name = format!("{}{}", crate::config::GLOBAL_HOOK_PREFIX, spec.name);
        }
        tracing::debug!(
            source = ?source,
            count = specs.len(),
            "hooks: loaded from global source"
        );
        all_specs.extend(specs);
        all_errors.extend(errors);
    }

    for source in project_sources {
        // A project source (`<dir>/.claude/settings.json`, `<dir>/.fuigo/hooks`, `<dir>/.cursor/hooks.json`) is read
        // only from inside `<dir>`: a hooks file or dir linked elsewhere on the machine is not loaded as project hooks.
        // `<dir>` is pinned (resolved once) here, when the load starts; a `<dir>` that cannot be resolved has nothing
        // to load.
        let owner = match project_source_owner(source).map(fuigo_dirs::contained::PinnedRoot::pin) {
            Some(Ok(root)) => Some(root),
            Some(Err(_)) => continue,
            None => None,
        };
        let (mut specs, errors) = load_from_source_scoped(
            source,
            false,
            fuigo_config::user_fuigo_home().as_deref(),
            owner.as_ref(),
        );
        for spec in &mut specs {
            spec.name = format!("{}{}", crate::config::PROJECT_HOOK_PREFIX, spec.name);
            spec.folder = Some(folder.to_path_buf());
        }
        tracing::debug!(
            source = ?source,
            count = specs.len(),
            "hooks: loaded from project source"
        );
        all_specs.extend(specs);
        all_errors.extend(errors);
    }

    (all_specs, all_errors)
}

/// What makes two hooks the same: (canonical event, command_raw, url_raw or what stands in for it, configured_matcher).
fn content_key(spec: &HookSpec) -> (HookEventName, String, String, String) {
    (
        spec.event.canonical(),
        spec.command_raw.clone().unwrap_or_default(),
        // An `mcp_tool` handler has neither, so its target stands in (two different tools are two hooks).
        spec.url_raw.clone().unwrap_or_else(|| {
            // A `prompt` or `agent` handler has none of them, so all that decides how it runs does (R-222), its timeout
            // included. JSON keeps the parts apart.
            if let Some(prompt) = &spec.prompt {
                return serde_json::json!([
                    spec.handler_type.as_str(),
                    prompt,
                    spec.model
                        .as_deref()
                        .map(str::trim)
                        .filter(|model| !model.is_empty()),
                    // An agent hook always goes on.
                    spec.continue_on_block && spec.handler_type == HandlerType::Prompt,
                    spec.timeout_ms
                ])
                .to_string();
            }
            spec.mcp_tool
                .as_ref()
                .map(|t| serde_json::to_string(t).unwrap_or_default())
                .unwrap_or_default()
        }),
        spec.configured_matcher.clone().unwrap_or_default(),
    )
}

/// `spec` repeats `kept`: the copy with the higher authority stays, the earlier one when they are equal.
fn merge_duplicate(kept: &mut HookSpec, mut spec: HookSpec) {
    // Whichever copy is kept, an opt-in to `failClosed` on either one survives: dropping it would turn a gate its owner
    // asked to fail closed back into one that fails open.
    let fail_closed = kept.fail_closed | spec.fail_closed;
    // A hook that also comes from outside the folder does not depend on the folder's trust.
    let folder = kept.folder.take().filter(|_| spec.folder.is_some());
    if spec.layer.authority_rank() > kept.layer.authority_rank() {
        tracing::debug!(
            hook_name = %spec.name,
            replaced = %kept.name,
            "hooks: higher-authority copy of a duplicate hook wins over the earlier lower-tier copy"
        );
        // Keep specs under their own event key when the duplicate pair used alias spellings (SubagentStop vs SubagentEnd)
        spec.event = kept.event;
        *kept = spec;
    } else {
        tracing::debug!(
            hook_name = %spec.name,
            event = %spec.event,
            matcher = ?spec.configured_matcher,
            "hooks: skipping duplicate hook (same content + matcher already loaded from earlier source)"
        );
    }
    kept.fail_closed = fail_closed;
    kept.folder = folder;
}

/// Build a registry from specs, deduping on (canonical event, command_raw, url_raw, configured_matcher) so a hook from several origins runs once.
/// Where a handler has neither a command nor a url, what it calls stands in for the url.
/// Earlier specs win, so callers place higher-authority first.
/// `timeout_ms`/`extra_env` are intentionally excluded from the key, except that a model hook's key has its timeout.
///
/// Exception: the copy with the highest [`HookProvenance::authority_rank`] wins regardless of arrival order.
/// Otherwise a byte-identical hook in a user-writable layer (which loads earlier) would shadow the root-owned copy's provenance.
/// With it would go the no-disable rule and the pinned timeout/env.
/// Rank ordering also settles managed-vs-managed pairs (`$FUIGO_HOME/requirements.toml` arrives before `/etc/fuigo`).
pub fn registry_from_specs_deduped(specs: Vec<HookSpec>) -> HookRegistry {
    let mut hooks: HashMap<HookEventName, Vec<HookSpec>> = HashMap::new();
    let mut seen_content: HashMap<(HookEventName, String, String, String), (HookEventName, usize)> =
        HashMap::new();
    for spec in specs {
        let key = content_key(&spec);
        match seen_content.get(&key) {
            None => {
                let event_specs = hooks.entry(spec.event).or_default();
                seen_content.insert(key, (spec.event, event_specs.len()));
                event_specs.push(spec);
            }
            Some(&(kept_event, kept_idx)) => {
                if let Some(kept) = hooks.get_mut(&kept_event).and_then(|v| v.get_mut(kept_idx)) {
                    merge_duplicate(kept, spec);
                }
            }
        }
    }
    HookRegistry { hooks }
}

/// Convenience wrapper: load hooks from a single global directory and optional project directory.
/// The shell integration calls this.
pub fn load_hooks(
    global_dir: Option<&Path>,
    project_dir: Option<&Path>,
) -> (HookRegistry, Vec<HookError>) {
    let global: Vec<HookSource<'_>> = global_dir.into_iter().map(HookSource::Directory).collect();
    let project: Vec<HookSource<'_>> = project_dir.into_iter().map(HookSource::Directory).collect();
    load_hooks_from_sources(&global, &project, project_dir.unwrap_or(Path::new("")))
}

/// `may_name_saved_key`: project sources never name the saved API key (P118); a global source's FILE may only when its
/// real path is under `$FUIGO_HOME/hooks/` (P147, S16/B32).
fn load_from_source(
    source: &HookSource<'_>,
    may_name_saved_key: bool,
) -> (Vec<HookSpec>, Vec<HookError>) {
    load_from_source_in(
        source,
        may_name_saved_key,
        fuigo_config::user_fuigo_home().as_deref(),
    )
}

/// The folder a project hook source belongs to: `<dir>` of `<dir>/<config dir>/<file or dir>`.
fn project_source_owner<'a>(source: &HookSource<'a>) -> Option<&'a Path> {
    let path = match source {
        HookSource::SettingsFile(path) | HookSource::Directory(path) => *path,
    };
    path.parent()?.parent()
}

/// [`load_from_source`] with the user's fuigo home given.
pub(crate) fn load_from_source_in(
    source: &HookSource<'_>,
    may_name_saved_key: bool,
    user_home: Option<&Path>,
) -> (Vec<HookSpec>, Vec<HookError>) {
    load_from_source_scoped(source, may_name_saved_key, user_home, None)
}

/// [`load_from_source_in`] held to `contain` when set (project sources): every hook file read must lie inside it,
/// checked on the opened file; a hooks directory linking outside it is not listed.
pub(crate) fn load_from_source_scoped(
    source: &HookSource<'_>,
    may_name_saved_key: bool,
    user_home: Option<&Path>,
    contain: Option<&fuigo_dirs::contained::PinnedRoot>,
) -> (Vec<HookSpec>, Vec<HookError>) {
    // P147: trust is decided per hook FILE by its real path, never by the source it was listed under: a global
    // `~/.claude/settings.json`, a `hooks-paths` target outside `$FUIGO_HOME/hooks`, a symlink in `$FUIGO_HOME/hooks`
    // that points outside it, and anything resolving into `worktrees/` or `plugins/` are all refused.
    let may_name = |file: &Path| {
        may_name_saved_key
            && fuigo_config::key_naming::hook_file_may_name_saved_key_in(file, user_home)
    };
    match source {
        HookSource::SettingsFile(path) => {
            load_hooks_from_settings_file(path, may_name(path), contain)
        }
        HookSource::Directory(dir) => load_hooks_from_directory(dir, &may_name, contain),
    }
}

/// A missing file or absent `hooks` key returns empty results, not an error.
fn load_hooks_from_settings_file(
    path: &Path,
    may_name_saved_key: bool,
    contain: Option<&fuigo_dirs::contained::PinnedRoot>,
) -> (Vec<HookSpec>, Vec<HookError>) {
    let content = match fuigo_dirs::contained::read_scoped(path, contain) {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return (Vec::new(), Vec::new());
            }
            return (
                Vec::new(),
                vec![HookError::ReadFile {
                    path: path.to_path_buf(),
                    source: e,
                }],
            );
        }
    };

    let (specs, errors) =
        config::parse_hook_file_with_key_naming(&content, path, may_name_saved_key);
    for err in &errors {
        tracing::warn!("hook loading from settings file: {err}");
    }
    (specs, errors)
}

fn load_hooks_from_directory(
    dir: &Path,
    may_name_saved_key: &dyn Fn(&Path) -> bool,
    contain: Option<&fuigo_dirs::contained::PinnedRoot>,
) -> (Vec<HookSpec>, Vec<HookError>) {
    let mut specs = Vec::new();
    let mut errors = Vec::new();
    if let Some(root) = contain
        && dir.exists()
        && !fuigo_dirs::contained::is_contained(dir, root)
    {
        tracing::warn!(
            path = %dir.display(),
            root = %root.path().display(),
            "project hooks directory links outside its folder; skipping"
        );
        return (specs, errors);
    }

    // Best-effort listing: a bad dirent is recorded and skipped so sibling hooks still load
    // (Sandbox fail-closed listing lives in fuigo_config.)
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                return (specs, errors);
            }
            errors.push(HookError::ReadFile {
                path: dir.to_path_buf(),
                source: e,
            });
            return (specs, errors);
        }
    };

    let mut json_files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push(HookError::ReadFile {
                    path: dir.to_path_buf(),
                    source: e,
                });
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fuigo_config::is_direct_hook_json_name(name) || !path.is_file() {
            continue;
        }
        json_files.push(path);
    }
    json_files.sort();

    for path in json_files {
        let content = match fuigo_dirs::contained::read_scoped(&path, contain) {
            Ok(c) => c,
            Err(e) => {
                errors.push(HookError::ReadFile {
                    path: path.clone(),
                    source: e,
                });
                continue;
            }
        };

        let (file_specs, file_errors) =
            config::parse_hook_file_with_key_naming(&content, &path, may_name_saved_key(&path));
        for err in &file_errors {
            tracing::warn!("hook loading: {err}");
        }
        specs.extend(file_specs);
        errors.extend(file_errors);
    }

    (specs, errors)
}

/// Check whether a path is a valid hook file (*.json, not hidden/temp).
#[cfg(test)]
fn is_valid_hook_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    fuigo_config::is_direct_hook_json_name(name) && path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_json(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    fn simple_hook(event: &str) -> String {
        simple_hook_with_id(event, "test")
    }

    /// A hook file whose command is keyed by `id`, so distinct ids avoid dedup.
    fn simple_hook_with_id(event: &str, id: &str) -> String {
        serde_json::json!({
            "hooks": {
                event: [{"hooks": [{"type": "command", "command": format!("{}.sh", id)}]}]
            }
        })
        .to_string()
    }

    #[test]
    fn gate_events_are_the_known_set() {
        use crate::event::GateKind;
        // Canonicalize first to dedup alias spellings into one set entry (`traits()` itself already canonicalizes, so it's safe on aliases)
        let gates: std::collections::HashSet<_> = HookEventName::ALL
            .iter()
            .map(|e| e.canonical())
            .filter(|e| e.traits().gate != GateKind::Observe)
            .collect();
        let expected: std::collections::HashSet<_> = [
            HookEventName::PreToolUse,
            HookEventName::PostToolUse,
            HookEventName::Stop,
            HookEventName::SubagentStop,
            HookEventName::UserPromptSubmit,
            HookEventName::PermissionRequest,
            HookEventName::PreCompact,
            HookEventName::PostToolBatch,
            HookEventName::WorktreeCreate,
            HookEventName::PreModelSwitch,
        ]
        .into_iter()
        .collect();
        assert_eq!(gates, expected, "gate events changed");
    }

    #[test]
    fn load_empty_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty());
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn load_nonexistent_dir() {
        let (registry, errors) = load_hooks(Some(Path::new("/nonexistent/path/hooks")), None);
        assert!(errors.is_empty());
        assert!(registry.is_empty());
    }

    #[test]
    fn load_single_hook() {
        let dir = tempfile::tempdir().unwrap();
        write_json(dir.path(), "safety.json", &simple_hook("PreToolUse"));

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(registry.len(), 1);
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 1);
    }

    #[test]
    fn lexicographic_ordering_across_files() {
        let dir = tempfile::tempdir().unwrap();
        write_json(
            dir.path(),
            "02-second.json",
            &simple_hook_with_id("PreToolUse", "second"),
        );
        write_json(
            dir.path(),
            "01-first.json",
            &simple_hook_with_id("PreToolUse", "first"),
        );
        write_json(
            dir.path(),
            "03-third.json",
            &simple_hook_with_id("PreToolUse", "third"),
        );

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        let commands: Vec<_> = hooks.iter().map(|h| h.command_raw.as_deref()).collect();
        assert_eq!(
            commands,
            [Some("first.sh"), Some("second.sh"), Some("third.sh")],
            "hooks must load in lexicographic file order (01-, 02-, 03-)"
        );
    }

    #[test]
    fn global_before_project() {
        let global = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        write_json(
            global.path(),
            "global.json",
            &simple_hook_with_id("PreToolUse", "global"),
        );
        write_json(
            project.path(),
            "project.json",
            &simple_hook_with_id("PreToolUse", "project"),
        );

        let (registry, errors) = load_hooks(Some(global.path()), Some(project.path()));
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 2);
    }

    #[test]
    fn skip_hidden_and_non_json_files() {
        let dir = tempfile::tempdir().unwrap();
        write_json(dir.path(), "valid.json", &simple_hook("SessionStart"));
        write_json(dir.path(), ".hidden.json", &simple_hook("SessionStart"));
        write_json(dir.path(), "backup.json~", "{}");
        write_json(dir.path(), "not-json.txt", "{}");
        write_json(dir.path(), "not-json.toml", "version = 1");

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn multiple_handlers_in_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            { "type": "command", "command": "a.sh" },
                            { "type": "command", "command": "b.sh" }
                        ]
                    }
                ]
            }
        }"#;
        write_json(dir.path(), "multi.json", content);

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 2);
    }

    #[test]
    fn invalid_file_skipped_others_loaded() {
        let dir = tempfile::tempdir().unwrap();
        write_json(dir.path(), "01-good.json", &simple_hook("SessionStart"));
        write_json(dir.path(), "02-bad.json", "not valid json {{{");
        write_json(dir.path(), "03-also-good.json", &simple_hook("SessionEnd"));

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert_eq!(errors.len(), 1);
        assert!(matches!(&errors[0], HookError::ParseFile { .. }));
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn all_hooks_covers_every_event_type() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"{
            "hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "command": "a.sh"}]}],
                "PreToolUse": [{"hooks": [{"type": "command", "command": "b.sh"}]}],
                "PostToolUse": [{"hooks": [{"type": "command", "command": "c.sh"}]}],
                "SessionEnd": [{"hooks": [{"type": "command", "command": "d.sh"}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "e.sh"}]}],
                "Notification": [{"hooks": [{"type": "command", "command": "f.sh"}]}],
                "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "g.sh"}]}],
                "SubagentStart": [{"hooks": [{"type": "command", "command": "h.sh"}]}],
                "SubagentStop": [{"hooks": [{"type": "command", "command": "i.sh"}]}],
                "SubagentEnd": [{"hooks": [{"type": "command", "command": "j.sh"}]}]
            }
        }"#;
        write_json(dir.path(), "all-events.json", content);

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(registry.len(), 10);

        let all = registry.all_hooks();
        let events: std::collections::HashSet<_> = all.iter().map(|h| h.event).collect();
        assert_eq!(
            events.len(),
            10,
            "all_hooks() must cover 10 distinct event types"
        );
    }

    #[test]
    fn is_valid_hook_file_cases() {
        let dir = tempfile::tempdir().unwrap();

        let valid = dir.path().join("hooks.json");
        std::fs::write(&valid, "").unwrap();
        assert!(is_valid_hook_file(&valid));

        let hidden = dir.path().join(".hidden.json");
        std::fs::write(&hidden, "").unwrap();
        assert!(!is_valid_hook_file(&hidden));

        let backup = dir.path().join("backup.json~");
        std::fs::write(&backup, "").unwrap();
        assert!(!is_valid_hook_file(&backup));

        let txt = dir.path().join("readme.txt");
        std::fs::write(&txt, "").unwrap();
        assert!(!is_valid_hook_file(&txt));

        let toml = dir.path().join("hooks.toml");
        std::fs::write(&toml, "").unwrap();
        assert!(!is_valid_hook_file(&toml)); // TOML no longer accepted
    }

    #[test]
    fn load_from_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"check.sh"}]}]}}"#,
        )
        .unwrap();

        let (registry, errors) =
            load_hooks_from_sources(&[HookSource::SettingsFile(&settings)], &[], Path::new("/"));
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn load_from_missing_settings_file() {
        let (registry, errors) = load_hooks_from_sources(
            &[HookSource::SettingsFile(Path::new(
                "/nonexistent/settings.json",
            ))],
            &[],
            Path::new("/"),
        );
        assert!(errors.is_empty());
        assert!(registry.is_empty());
    }

    #[test]
    fn load_from_settings_file_no_hooks_key() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, r#"{"theme": "dark", "model": "grok-3"}"#).unwrap();

        let (registry, errors) =
            load_hooks_from_sources(&[HookSource::SettingsFile(&settings)], &[], Path::new("/"));
        assert!(errors.is_empty());
        assert!(registry.is_empty());
    }

    #[test]
    fn mixed_sources_settings_and_directory() {
        let dir = tempfile::tempdir().unwrap();

        let settings = dir.path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"from-settings.sh"}]}]}}"#,
        )
        .unwrap();

        let hooks_dir = dir.path().join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        write_json(&hooks_dir, "extra.json", &simple_hook("SessionStart"));

        let (registry, errors) = load_hooks_from_sources(
            &[
                HookSource::SettingsFile(&settings),
                HookSource::Directory(&hooks_dir),
            ],
            &[],
            Path::new("/"),
        );
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.hooks_for(HookEventName::PreToolUse).len(), 1);
        assert_eq!(registry.hooks_for(HookEventName::SessionStart).len(), 1);
    }

    #[test]
    fn global_and_project_settings_merged() {
        let dir = tempfile::tempdir().unwrap();

        let global_settings = dir.path().join("global.json");
        std::fs::write(
            &global_settings,
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"global.sh"}]}]}}"#,
        )
        .unwrap();

        let project_settings = dir.path().join("project.json");
        std::fs::write(
            &project_settings,
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"project.sh"}]}]}}"#,
        )
        .unwrap();

        let (registry, errors) = load_hooks_from_sources(
            &[HookSource::SettingsFile(&global_settings)],
            &[HookSource::SettingsFile(&project_settings)],
            Path::new("/"),
        );
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 2);
        assert!(hooks[0].name.starts_with("global/"));
        assert!(hooks[1].name.starts_with("project/"));
    }

    /// Duplicates merge on content, and a `failClosed` opt-in on either copy survives whichever copy is kept.
    #[test]
    fn dedup_keeps_fail_closed_from_either_copy() {
        let spec = |name: &str, layer, fail_closed| crate::config::HookSpec {
            name: name.to_string(),
            event: HookEventName::PreToolUse,
            handler_type: crate::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: Some("gate.sh".into()),
            command_raw: Some("gate.sh".to_string()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5000,
            fail_closed,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        };
        use crate::config::HookProvenance;
        for (first, second) in [
            (HookProvenance::File, HookProvenance::File),
            (HookProvenance::File, HookProvenance::Requirements),
        ] {
            // The opt-in on the later copy, then on the earlier one.
            for (a, b) in [(false, true), (true, false)] {
                let registry = registry_from_specs_deduped(vec![
                    spec("one", first, a),
                    spec("two", second, b),
                ]);
                let hooks = registry.hooks_for(HookEventName::PreToolUse);
                assert_eq!(hooks.len(), 1);
                assert!(hooks[0].fail_closed, "({first:?}, {a}) + ({second:?}, {b})");
            }
        }
        let registry = registry_from_specs_deduped(vec![
            spec("one", HookProvenance::File, false),
            spec("two", HookProvenance::File, false),
        ]);
        assert!(!registry.hooks_for(HookEventName::PreToolUse)[0].fail_closed);
    }

    /// R-222: a model hook is a duplicate only of one that runs exactly the same, so no gate vanishes behind a near twin.
    #[test]
    fn model_hooks_are_duplicates_only_when_they_run_the_same() {
        let load = |handlers: &[serde_json::Value]| {
            let specs = handlers.iter().flat_map(|handler| {
                let hooks = serde_json::json!({ "PreToolUse": [{ "hooks": [handler] }] });
                let (specs, errors) = crate::config::parse_hooks_from_value(&hooks, "file");
                assert!(errors.is_empty(), "{errors:?}");
                specs
            });
            registry_from_specs_deduped(specs.collect())
        };
        let base = serde_json::json!({ "type": "prompt", "prompt": "a", "model": "m" });
        let twin = |key: &str, value: serde_json::Value| {
            let mut twin = base.clone();
            twin[key] = value;
            twin
        };
        for other in [
            twin("prompt", "b".into()),
            twin("type", "agent".into()),
            twin("model", "n".into()),
            twin("model", serde_json::Value::Null),
            twin("continueOnBlock", true.into()),
            twin("timeout", 7.into()),
        ] {
            let registry = load(&[base.clone(), other.clone()]);
            assert_eq!(
                registry.hooks_for(HookEventName::PreToolUse).len(),
                2,
                "{other}"
            );
        }
        // Parts that would join to the same text.
        let split = |prompt: &str, model: &str| serde_json::json!({ "type": "prompt", "prompt": prompt, "model": model });
        let registry = load(&[split("a\",\"b", "c"), split("a", "b\",\"c")]);
        assert_eq!(registry.hooks_for(HookEventName::PreToolUse).len(), 2);

        // `continueOnBlock` does nothing for an agent hook, and an empty model is no model.
        let agent = serde_json::json!({ "type": "agent", "prompt": "a" });
        for (key, value) in [("continueOnBlock", true.into()), ("model", " ".into())] {
            let mut twin = agent.clone();
            twin[key] = value;
            let registry = load(&[agent.clone(), twin]);
            assert_eq!(registry.hooks_for(HookEventName::PreToolUse).len(), 1);
        }

        // The same hook from two files runs, and is paid for, once; a wish to fail closed on either copy is kept.
        let registry = load(&[base.clone(), twin("onFailure", "block".into())]);
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 1);
        assert!(hooks[0].fail_closed);
    }

    /// A plugin's hooks join the registry after the files': its copy of a model hook must not run, and cost, again.
    #[test]
    fn an_appended_twin_of_a_model_hook_runs_once() {
        use crate::config::HookProvenance as P;
        let load = |event: &str, handler: &str, layer: P, name: &str| {
            let (key, text) = match handler {
                "command" => ("command", "true"),
                _ => ("prompt", "a"),
            };
            let hook = serde_json::json!({ "type": handler, key: text });
            let hooks = serde_json::json!({ event: [{ "matcher": "x", "hooks": [hook] }] });
            let (mut specs, errors) = crate::config::parse_hooks_from_value(&hooks, name);
            assert!(errors.is_empty(), "{errors:?}");
            specs[0].layer = layer;
            specs
        };
        for handler in ["prompt", "agent"] {
            // The copy with the higher authority stays; a file and a plugin are equal, so the one already there does.
            for (first, second, kept) in [
                (P::File, P::Plugin, "one"),
                (P::Plugin, P::Requirements, "two"),
                (P::Requirements, P::Plugin, "one"),
            ] {
                let mut registry =
                    registry_from_specs_deduped(load("PreToolUse", handler, first, "one"));
                let mut twin = load("PreToolUse", handler, second, "two");
                twin[0].fail_closed = true;
                registry.append_specs(twin);
                let hooks = registry.hooks_for(HookEventName::PreToolUse);
                assert_eq!(hooks.len(), 1, "{handler} {first:?} {second:?}");
                assert!(hooks[0].name.starts_with(kept), "{}", hooks[0].name);
                assert!(hooks[0].fail_closed, "an opt-in on either copy is kept");
            }
            // Two spellings of one event.
            let mut registry =
                registry_from_specs_deduped(load("SubagentStop", handler, P::File, "one"));
            registry.append_specs(load("SubagentEnd", handler, P::Plugin, "two"));
            assert_eq!(registry.len(), 1, "{handler}");
            // Another event is another hook.
            registry.append_specs(load("Stop", handler, P::Plugin, "two"));
            assert_eq!(registry.len(), 2, "{handler}");
        }
        // Other handlers are appended as before.
        let mut registry =
            registry_from_specs_deduped(load("PreToolUse", "command", P::File, "one"));
        registry.append_specs(load("PreToolUse", "command", P::Plugin, "two"));
        assert_eq!(registry.len(), 2);
    }

    /// A byte-identical duplicate must not shadow a managed hook's provenance.
    /// Whichever order the copies arrive in, the surviving spec is the managed-policy copy, so the no-disable rule and the pinned timeout/env hold.
    /// Ordinary duplicates stay first-wins.
    #[test]
    fn dedup_keeps_the_managed_policy_copy_regardless_of_order() {
        let spec = |name: &str, layer, timeout_ms| crate::config::HookSpec {
            name: name.to_string(),
            event: HookEventName::PreToolUse,
            handler_type: crate::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: Some("pinned.sh".into()),
            command_raw: Some("pinned.sh".to_string()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms,
            fail_closed: false,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        };
        use crate::config::HookProvenance;

        // User copy first (the shadowing order): the root-owned copy wins.
        let registry = registry_from_specs_deduped(vec![
            spec("user:pre[0]", HookProvenance::User, 1),
            spec(
                "requirements/system:pre[0]",
                HookProvenance::Requirements,
                5000,
            ),
        ]);
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].layer, HookProvenance::Requirements);
        assert_eq!(hooks[0].timeout_ms, 5000, "pinned copy's fields survive");
        assert!(hooks[0].is_managed_policy());

        // Root-owned copy first: unchanged (first-wins already keeps it).
        let registry = registry_from_specs_deduped(vec![
            spec(
                "requirements/system:pre[0]",
                HookProvenance::Requirements,
                5000,
            ),
            spec("user:pre[0]", HookProvenance::User, 1),
        ]);
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].layer, HookProvenance::Requirements);

        // Managed-vs-managed pair: `$FUIGO_HOME/requirements.toml` arrives before `/etc/fuigo`, but the root-owned tier outranks it
        // The no-disable rule and pinned fields must not resolve under the user-writable copy
        let registry = registry_from_specs_deduped(vec![
            spec(
                "requirements/user:pre[0]",
                HookProvenance::UserRequirements,
                1,
            ),
            spec("system_managed:pre[0]", HookProvenance::SystemManaged, 5000),
        ]);
        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].layer, HookProvenance::SystemManaged);
        assert_eq!(hooks[0].timeout_ms, 5000);
        assert!(hooks[0].is_managed_policy());
    }

    /// Managed-policy hooks count as enabled for the stop-gate hot-path guard even when their name is in the disabled-hooks state.
    /// User hooks honor it.
    #[test]
    fn has_enabled_hooks_counts_managed_hooks_despite_disable_state() {
        let mut spec = crate::config::HookSpec {
            name: "requirements/system:stop[0].hooks[0]".to_string(),
            event: HookEventName::Stop,
            handler_type: crate::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: false, // disable signal; managed policy must ignore it
            command: Some("stop.sh".into()),
            command_raw: Some("stop.sh".to_string()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer: crate::config::HookProvenance::Requirements,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        };
        let mut registry = HookRegistry::default();
        registry.append_specs(vec![spec.clone()]);
        assert!(
            registry.has_enabled_hooks_for_canonical(HookEventName::Stop),
            "managed-policy hook must count as enabled"
        );

        spec.layer = crate::config::HookProvenance::File;
        let mut registry = HookRegistry::default();
        registry.append_specs(vec![spec]);
        assert!(
            !registry.has_enabled_hooks_for_canonical(HookEventName::Stop),
            "a disabled file hook must not count"
        );
    }

    #[test]
    fn deduplicates_hooks_with_same_content_across_sources() {
        let dir = tempfile::tempdir().unwrap();

        let global_settings = dir.path().join("global.json");
        std::fs::write(
            &global_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"safety.sh"}]}]}}"#,
        )
        .unwrap();

        let claude_settings = dir.path().join("claude.json");
        std::fs::write(
            &claude_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"safety.sh"}]}]}}"#,
        )
        .unwrap();

        let cursor_settings = dir.path().join("cursor.json");
        std::fs::write(
            &cursor_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"safety.sh"}]}]}}"#,
        )
        .unwrap();

        let (registry, errors) = load_hooks_from_sources(
            &[
                HookSource::SettingsFile(&global_settings),
                HookSource::SettingsFile(&claude_settings),
                HookSource::SettingsFile(&cursor_settings),
            ],
            &[],
            Path::new("/"),
        );
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::SessionStart);
        assert_eq!(
            hooks.len(),
            1,
            "expected exactly 1 SessionStart hook after dedup, got {}",
            hooks.len()
        );
        assert!(
            hooks[0].name.starts_with("global/"),
            "first source (global) should win, got: {}",
            hooks[0].name
        );
    }

    /// A hook registered under both `SubagentStop` and `SubagentEnd` dedups on the canonical event, so it runs once.
    #[test]
    fn deduplicates_hooks_across_alias_spellings() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{"hooks":{
                "SubagentStop":[{"hooks":[{"type":"command","command":"notify.sh"}]}],
                "SubagentEnd":[{"hooks":[{"type":"command","command":"notify.sh"}]}]
            }}"#,
        )
        .unwrap();

        let (registry, errors) =
            load_hooks_from_sources(&[HookSource::SettingsFile(&settings)], &[], Path::new("/"));
        assert!(errors.is_empty());
        assert_eq!(
            registry
                .hooks_for_canonical(HookEventName::SubagentStop)
                .len(),
            1,
            "alias spelling must not double-register the same hook"
        );
    }

    #[test]
    fn different_commands_not_deduplicated() {
        let dir = tempfile::tempdir().unwrap();

        let global_settings = dir.path().join("global.json");
        std::fs::write(
            &global_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"first.sh"}]}]}}"#,
        )
        .unwrap();

        let claude_settings = dir.path().join("claude.json");
        std::fs::write(
            &claude_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"second.sh"}]}]}}"#,
        )
        .unwrap();

        let (registry, errors) = load_hooks_from_sources(
            &[
                HookSource::SettingsFile(&global_settings),
                HookSource::SettingsFile(&claude_settings),
            ],
            &[],
            Path::new("/"),
        );
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::SessionStart);
        assert_eq!(
            hooks.len(),
            2,
            "expected 2 SessionStart hooks with different commands, got {}",
            hooks.len()
        );
    }

    #[test]
    fn different_event_types_not_deduplicated() {
        let dir = tempfile::tempdir().unwrap();

        let settings = dir.path().join("settings.json");
        std::fs::write(
            &settings,
            r#"{
                "hooks": {
                    "SessionStart": [{"hooks": [{"type": "command", "command": "hook.sh"}]}],
                    "SessionEnd": [{"hooks": [{"type": "command", "command": "hook.sh"}]}]
                }
            }"#,
        )
        .unwrap();

        let (registry, errors) =
            load_hooks_from_sources(&[HookSource::SettingsFile(&settings)], &[], Path::new("/"));
        assert!(errors.is_empty());
        assert_eq!(registry.hooks_for(HookEventName::SessionStart).len(), 1);
        assert_eq!(registry.hooks_for(HookEventName::SessionEnd).len(), 1);
    }

    /// The same command in multiple files within one directory dedups to a single run.
    #[test]
    fn same_command_in_same_directory_deduplicated() {
        let dir = tempfile::tempdir().unwrap();

        write_json(
            dir.path(),
            "01-first.json",
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"same.sh"}]}]}}"#,
        );
        write_json(
            dir.path(),
            "02-second.json",
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"same.sh"}]}]}}"#,
        );

        let (registry, errors) = load_hooks(Some(dir.path()), None);
        assert!(errors.is_empty());
        let hooks = registry.hooks_for(HookEventName::SessionStart);
        assert_eq!(
            hooks.len(),
            1,
            "expected exactly 1 SessionStart hook after dedup, got {}",
            hooks.len()
        );
    }

    #[test]
    fn realistic_claude_settings_discovery() {
        let dir = tempfile::tempdir().unwrap();

        let claude_settings = dir.path().join("settings.json");
        std::fs::write(
            &claude_settings,
            r#"{
                "model": "claude-sonnet-4-20250514",
                "permissions": {"allow": ["Bash(npm test)"]},
                "hooks": {
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "check.sh"}]}
                    ]
                },
                "mcpServers": {"memory": {"command": "npx"}}
            }"#,
        )
        .unwrap();

        let (registry, errors) = load_hooks_from_sources(
            &[HookSource::SettingsFile(&claude_settings)],
            &[],
            Path::new("/"),
        );
        assert!(errors.is_empty(), "errors: {errors:?}");
        assert_eq!(registry.len(), 1);
    }

    /// A spec as serde restores it from the wire: compiled matcher cleared, pattern still set.
    fn recompile_test_spec(
        name: &str,
        configured_matcher: Option<&str>,
    ) -> crate::config::HookSpec {
        use std::path::PathBuf;
        crate::config::HookSpec {
            name: name.into(),
            event: HookEventName::PreToolUse,
            handler_type: crate::config::HandlerType::Command,
            configured_matcher: configured_matcher.map(str::to_owned),
            matcher: None,
            enabled: true,
            command: Some(PathBuf::from("hook.sh")),
            command_raw: Some("hook.sh".into()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5_000,
            fail_closed: false,
            source_dir: PathBuf::from("/tmp"),
            extra_env: Default::default(),
            layer: crate::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }
    }

    #[test]
    fn recompile_matchers_leaves_intentional_match_all() {
        let mut registry = HookRegistry::default();
        registry.append_specs(vec![recompile_test_spec("all", None)]);
        registry.recompile_matchers();

        assert!(
            registry.hooks_for(HookEventName::PreToolUse)[0]
                .matcher
                .is_none(),
            "no configured pattern must stay match-all (matcher None)"
        );
    }

    #[test]
    fn recompile_matchers_isolates_invalid_sibling() {
        let mut registry = HookRegistry::default();
        registry.append_specs(vec![
            recompile_test_spec("ok", Some("Bash")),
            recompile_test_spec("broken", Some("[invalid")),
        ]);
        registry.recompile_matchers();

        let hooks = registry.hooks_for(HookEventName::PreToolUse);
        assert_eq!(hooks.len(), 2);
        let by_name: std::collections::HashMap<_, _> =
            hooks.iter().map(|h| (h.name.as_str(), h)).collect();

        let ok = by_name["ok"]
            .matcher
            .as_ref()
            .expect("valid sibling must recompile");
        assert!(ok.is_match("run_terminal_command"));
        assert!(!ok.is_match("read_file"));

        let broken = by_name["broken"]
            .matcher
            .as_ref()
            .expect("invalid sibling must become never-match");
        assert!(!broken.is_match("run_terminal_command"));
        assert!(!broken.is_match("Bash"));
        assert!(!broken.is_match("read_file"));
    }

    /// m4: project hook sources (`<dir>/.claude/settings.json`, `<dir>/.fuigo/hooks/*.json`, the dir itself) linking
    /// outside `<dir>` are not loaded; an in-folder link and a global source's link still are.
    #[cfg(unix)]
    #[test]
    fn m4_project_hook_sources_linked_outside_their_folder_are_not_loaded() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        write_json(
            &outside,
            "settings.json",
            &simple_hook_with_id("SessionStart", "outside-settings"),
        );
        write_json(
            &outside,
            "hooks.json",
            &simple_hook_with_id("SessionStart", "outside-file"),
        );
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".claude")).unwrap();
        symlink(
            outside.join("settings.json"),
            repo.join(".claude").join("settings.json"),
        )
        .unwrap();
        let hooks = repo.join(".fuigo").join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        symlink(outside.join("hooks.json"), hooks.join("leak.json")).unwrap();
        write_json(
            &repo,
            "own.json",
            &simple_hook_with_id("SessionStart", "own-linked"),
        );
        symlink(repo.join("own.json"), hooks.join("own.json")).unwrap();
        let sub = repo.join("sub");
        std::fs::create_dir_all(sub.join(".fuigo")).unwrap();
        symlink(&outside, sub.join(".fuigo").join("hooks")).unwrap();

        let settings = repo.join(".claude").join("settings.json");
        let sub_hooks = sub.join(".fuigo").join("hooks");
        let (specs, _) = collect_specs_from_sources(
            &[],
            &[
                HookSource::SettingsFile(&settings),
                HookSource::Directory(&hooks),
                HookSource::Directory(&sub_hooks),
            ],
            Path::new("/"),
        );
        // Hook names carry the file stem (commands are redacted in Debug): only `own.json` may load.
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 1, "outside hooks loaded: {names:?}");
        assert!(
            names[0].starts_with("project/own:"),
            "in-folder linked hook missing: {names:?}"
        );

        // A global (user) source follows links.
        let (global, _) =
            collect_specs_from_sources(&[HookSource::SettingsFile(&settings)], &[], Path::new("/"));
        assert!(
            !global.is_empty(),
            "a global source's link must still be followed"
        );
    }
}
