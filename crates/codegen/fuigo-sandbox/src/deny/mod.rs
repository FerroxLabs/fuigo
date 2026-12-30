//! Kernel-enforced deny paths for sandbox profiles.
//!
//! macOS: Seatbelt platform rules via [`nono::CapabilitySet::add_platform_rule`].
//! Linux: Landlock cannot deny a subpath of an allowed tree; read-deny is enforced via bwrap bind-over (see [`crate::bwrap_reexec_command`]).

#[cfg(all(feature = "enforce", unix))]
use nono::CapabilitySet;
use std::path::{Path, PathBuf};

// Glob deny entries (detection, macOS regex translation, Linux launch-time expansion) live in a submodule; re-exported so call sites use `deny::…`
// The per-command Seatbelt backend needs the macOS translation without `nono`, so the module also builds on macOS when `enforce` is off.
#[cfg(any(all(feature = "enforce", unix), target_os = "macos"))]
mod glob;

/// Whether a raw config entry is a glob pattern rather than an exact path.
/// True iff it contains a gitignore-style metacharacter (`*`, `?`, `[`).
/// The single classifier for both `deny` entries and `read_only`/`read_write` allow paths.
pub(crate) fn is_glob(entry: &str) -> bool {
    entry.contains(['*', '?', '['])
}
#[cfg(all(feature = "enforce", target_os = "linux"))]
pub(crate) use glob::{DENY_GLOB_CAPS, expand_deny_globs};
#[cfg(any(target_os = "macos", all(test, feature = "enforce", unix)))]
pub(crate) use glob::{
    anchored_glob_regex, seatbelt_regex_filter, split_glob_root, validate_deny_glob,
};
#[cfg(all(feature = "enforce", unix))]
pub(crate) use glob::{apply_deny_globs_to_capability_set, partition_deny_entries};

/// Escape a path for use inside a Seatbelt `(literal "...")` / `(subpath "...")` filter.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn escape_seatbelt_path(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    // Reject all control chars (matching nono's escape_path); silently passing one through would target a different path than intended
    if s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// All literal paths a deny rule must cover on macOS: the as-given path, its canonical form, and the `/private` firmlink alias of each.
/// Covering the alias (e.g. `/tmp/x` <-> `/private/tmp/x`) means a deny cannot be bypassed via it.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn macos_deny_aliases(path: &Path, canonical: &Path) -> Vec<PathBuf> {
    let mut forms: Vec<PathBuf> = vec![path.to_path_buf()];
    // Compare spellings, not `Path` equality: `Path` ignores `.` components, but Seatbelt
    // matches the literal string, so `<ws>/./x` and `<ws>/x` need a rule each.
    if canonical.as_os_str() != path.as_os_str() {
        forms.push(canonical.to_path_buf());
    }
    for form in forms.clone() {
        if let Some(alias) = toggle_private_prefix(&form)
            && !forms.iter().any(|f| f.as_os_str() == alias.as_os_str())
        {
            forms.push(alias);
        }
    }
    forms
}

/// Toggle the macOS `/private` firmlink prefix for `/tmp`, `/var`, `/etc` (e.g. `/private/tmp/x` <-> `/tmp/x`).
/// Returns `None` for unaffected paths.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn toggle_private_prefix(path: &Path) -> Option<PathBuf> {
    let s = path.to_str()?;
    for dir in ["tmp", "var", "etc"] {
        if let Some(rest) = s.strip_prefix(&format!("/private/{dir}"))
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return Some(PathBuf::from(format!("/{dir}{rest}")));
        }
        if let Some(rest) = s.strip_prefix(&format!("/{dir}"))
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return Some(PathBuf::from(format!("/private/{dir}{rest}")));
        }
    }
    None
}

/// Specific Seatbelt write sub-actions denied for a denied path.
///
/// `(deny file-write* ...)` alone does NOT win: nono emits platform rules between the read-allows and the write-allows.
/// The broad workspace `(allow file-write* (subpath <ws>))` is thus emitted AFTER our deny and wins by last-match.
/// That leaves an in-workspace denied path writable, so `mv x y && cat y` could relocate and read it.
/// Empirically, denying each concrete write sub-action makes the deny win regardless of emission order.
/// (Each sub-action is more specific than the `file-write*` grant.)
/// That fully blocks overwrite AND relocation (rename/unlink).
/// This is observed per-operation rule-list behavior, not a guaranteed action-specificity rule; the macOS e2e is the contract.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
const SEATBELT_WRITE_DENY_ACTIONS: &[&str] = &[
    "file-write-data",
    "file-write-create",
    "file-write-unlink",
    "file-write-mode",
    "file-write-owner",
    "file-write-flags",
    "file-write-times",
    "file-write-setugid",
    // A hard link of a denied path made in a writable root on the same volume would be a second
    // name for the same file, written through without this rule's path (P177, Grok MEDIUM 4).
    // Checked on macOS 26.3 with `sandbox-exec`: `(deny file-link (literal F))` emitted before a
    // `file-write*` grant blocks `ln F <root>/alias`; nono emits no `file-link` allow.
    "file-link",
];

/// Emit the full read and write deny rule set for a single Seatbelt `filter` (`(literal ...)` or `(subpath ...)`).
/// See [`SEATBELT_WRITE_DENY_ACTIONS`] for why the specific write sub-actions are required in addition to `file-write*`.
#[cfg(all(feature = "enforce", target_os = "macos"))]
fn emit_seatbelt_deny(caps: &mut CapabilitySet, filter: &str) -> anyhow::Result<()> {
    // Read-deny wins via last-match (platform rules are emitted after read-allows).
    caps.add_platform_rule(format!("(deny file-read* {filter})"))?;
    // Catch-all write-deny (wins for out-of-workspace paths with no competing write grant, e.g. ~/.ssh) ...
    // ... plus action-specific write denies that also win inside the workspace.
    for rule in seatbelt_write_deny_rules(filter) {
        caps.add_platform_rule(rule)?;
    }
    Ok(())
}

/// Seatbelt filters for a read-and-write deny of one escaped path form.
/// An existing directory gets `subpath`, an existing file `literal`. A path that does not exist at
/// launch gets both, so a directory created there later is denied together with its children.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn seatbelt_read_write_deny_filters(escaped: &str, canonical: &Path) -> Vec<String> {
    let literal = format!("(literal \"{escaped}\")");
    let subpath = format!("(subpath \"{escaped}\")");
    if deny_path_is_dir(canonical) {
        vec![subpath]
    } else if std::fs::symlink_metadata(canonical).is_err() {
        vec![literal, subpath]
    } else {
        vec![literal]
    }
}

/// Write-only Seatbelt deny rules for one filter (hook sources stay readable).
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn seatbelt_write_deny_rules(filter: &str) -> Vec<String> {
    std::iter::once(format!("(deny file-write* {filter})"))
        .chain(
            SEATBELT_WRITE_DENY_ACTIONS
                .iter()
                .map(|action| format!("(deny {action} {filter})")),
        )
        .collect()
}

// Unlink blocks rename of the node; create blocks replacement
// Specific sub-actions (not bare file-write*) win against later allow-write* grants
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
const SEATBELT_ANCESTOR_NODE_DENY_ACTIONS: &[&str] = &["file-write-unlink", "file-write-create"];

#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
fn seatbelt_node_deny_rules(filter: &str) -> Vec<String> {
    SEATBELT_ANCESTOR_NODE_DENY_ACTIONS
        .iter()
        .map(|action| format!("(deny {action} {filter})"))
        .collect()
}

/// Seatbelt platform rules rendered for a set of entries, and every literal path they name (so
/// explicit file caps colliding with one can be removed). Pure, so it is tested on every Unix.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
#[derive(Debug, Default)]
pub(crate) struct SeatbeltRules {
    pub rules: Vec<String>,
    pub paths: Vec<PathBuf>,
}

#[cfg(all(feature = "enforce", target_os = "macos"))]
impl SeatbeltRules {
    pub(crate) fn add_to(self, caps: &mut CapabilitySet) -> anyhow::Result<()> {
        for rule in self.rules {
            caps.add_platform_rule(rule)?;
        }
        let _ = caps.remove_exact_file_caps_for_paths(&self.paths);
        Ok(())
    }
}

/// The leaf's parents up to the deepest containing writable root; outside all roots the result is empty.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
pub(crate) fn ancestors_within_writable_roots(
    path: &Path,
    writable_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let root = writable_roots
        .iter()
        .filter(|r| path == r.as_path() || path.starts_with(r))
        .max_by_key(|r| r.components().count());
    let Some(root) = root else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for anc in fuigo_config::existing_ancestor_chain(path) {
        if anc == *root || anc.starts_with(root) {
            out.push(anc);
        }
    }
    if path != root.as_path() && root.exists() && !out.iter().any(|p| p == root) {
        out.push(root.clone());
    }
    out
}

#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
pub(crate) fn render_write_deny_rules(
    entries: &[(PathBuf, bool)],
    writable_roots: &[PathBuf],
) -> anyhow::Result<SeatbeltRules> {
    let mut out = SeatbeltRules::default();
    let mut ancestor_seen = std::collections::HashSet::new();
    for (path, is_dir) in entries {
        let canonical = canonicalize_existing_prefix(path);
        let use_subpath = *is_dir
            || deny_path_is_dir(&canonical)
            || std::fs::symlink_metadata(&canonical).is_err();
        for form in macos_deny_aliases(path, &canonical) {
            let Some(escaped) = escape_seatbelt_path(&form) else {
                anyhow::bail!("cannot escape write-deny path {form:?} for Seatbelt");
            };
            out.rules.extend(seatbelt_write_deny_rules(&format!(
                "(literal \"{escaped}\")"
            )));
            if use_subpath {
                out.rules.extend(seatbelt_write_deny_rules(&format!(
                    "(subpath \"{escaped}\")"
                )));
            }
            out.paths.push(form);
        }
        for anc in ancestors_within_writable_roots(path, writable_roots) {
            if !ancestor_seen.insert(anc.clone()) {
                continue;
            }
            let anc_canon = dunce::canonicalize(&anc).unwrap_or_else(|_| anc.clone());
            for form in macos_deny_aliases(&anc, &anc_canon) {
                let Some(escaped) = escape_seatbelt_path(&form) else {
                    anyhow::bail!("cannot escape ancestor write-deny path {form:?} for Seatbelt");
                };
                out.rules.extend(seatbelt_node_deny_rules(&format!(
                    "(literal \"{escaped}\")"
                )));
                out.paths.push(form);
            }
        }
    }
    Ok(out)
}

/// [`render_write_deny_rules`] for the hook sources and server configs. One that does not exist yet may be judged by the
/// spelling the command gives, so on a volume that compares names without case it is denied in any letter case too.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
pub(crate) fn render_hook_write_deny_rules(
    entries: &[(PathBuf, bool)],
    writable_roots: &[PathBuf],
) -> anyhow::Result<SeatbeltRules> {
    use crate::command::canonical::{VolumeRule, case_insensitive_regex_body};
    let mut out = render_write_deny_rules(entries, writable_roots)?;
    if VolumeRule::current() != VolumeRule::Apfs {
        return Ok(out);
    }
    for (path, _) in entries {
        let canonical = canonicalize_existing_prefix(path);
        if std::fs::symlink_metadata(&canonical).is_ok() {
            continue;
        }
        for form in macos_deny_aliases(path, &canonical) {
            let filter = form
                .to_str()
                .and_then(case_insensitive_regex_body)
                .and_then(|body| seatbelt_regex_filter(&format!("^{body}(/.*)?$")));
            let Some(filter) = filter else {
                anyhow::bail!("cannot express write-deny path {form:?} for Seatbelt");
            };
            out.rules.extend(seatbelt_write_deny_rules(&filter));
        }
    }
    Ok(out)
}

/// Write-only deny for hook sources. Linux is a no-op (bwrap).
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn apply_write_deny_paths_to_capability_set(
    caps: &mut CapabilitySet,
    entries: &[(PathBuf, bool)],
    writable_roots: &[PathBuf],
) -> anyhow::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        render_hook_write_deny_rules(entries, writable_roots)?.add_to(caps)?;
        tracing::info!(
            count = entries.len(),
            "Applied Seatbelt write-deny for Fuigo-owned direct hook sources"
        );
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (caps, writable_roots);
    }
    Ok(())
}

/// Deny re-pointing each symlink in `nodes` (unlink and create of the link itself), never the tree
/// it leads to, so a grant beneath the target stands. Spelled as given and by its `/private`
/// alias, not canonicalised (that would deny the target).
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
pub(crate) fn render_link_node_rules(
    nodes: &[PathBuf],
    writable_roots: &[PathBuf],
) -> anyhow::Result<SeatbeltRules> {
    let mut out = SeatbeltRules::default();
    // A node's own directories inside a writable root are pinned too:
    // otherwise a link's parent could be swapped for a prepared one holding a new target
    let mut all: Vec<PathBuf> = Vec::new();
    for node in nodes {
        for anc in ancestors_within_writable_roots(node, writable_roots) {
            if !all.contains(&anc) {
                all.push(anc);
            }
        }
        if !all.contains(node) {
            all.push(node.clone());
        }
    }
    for node in &all {
        let forms = std::iter::once(node.clone()).chain(toggle_private_prefix(node));
        for form in forms {
            let Some(escaped) = escape_seatbelt_path(&form) else {
                anyhow::bail!("cannot escape link-node write-deny path {form:?} for Seatbelt");
            };
            out.rules.extend(seatbelt_node_deny_rules(&format!(
                "(literal \"{escaped}\")"
            )));
            out.paths.push(form);
        }
    }
    Ok(out)
}

/// The macOS rules for the git and home write-deny entries: each name and tree write-denied, and
/// each link node and each missing directory on the way to a name (`MissingAncestor`) denied as a
/// node (its creation and unlink), never as a tree. A Linux pin and the caches it keeps writable
/// are no rule: Seatbelt denies each protected name in the directory instead.
#[cfg(all(feature = "enforce", unix, any(target_os = "macos", test)))]
pub(crate) fn render_git_write_deny_rules(
    entries: &[crate::git_write_deny::GitProtectedPath],
    writable_roots: &[PathBuf],
) -> anyhow::Result<SeatbeltRules> {
    use crate::git_write_deny::GitPathKind;
    let (nodes, named): (Vec<_>, Vec<_>) = entries
        .iter()
        .filter(|entry| entry.kind.is_denied_by_name())
        .partition(|entry| {
            matches!(
                entry.kind,
                GitPathKind::LinkNode | GitPathKind::MissingAncestor
            )
        });
    let pairs: Vec<(PathBuf, bool)> = named
        .iter()
        .map(|entry| (entry.path.clone(), entry.kind.is_dir()))
        .collect();
    let mut out = if pairs.is_empty() {
        SeatbeltRules::default()
    } else {
        render_write_deny_rules(&pairs, writable_roots)?
    };
    let nodes: Vec<PathBuf> = nodes.iter().map(|entry| entry.path.clone()).collect();
    let linked = render_link_node_rules(&nodes, writable_roots)?;
    out.rules.extend(linked.rules);
    out.paths.extend(linked.paths);
    Ok(out)
}

/// The git and home write-deny (macOS Seatbelt; Linux via the bwrap hook plan).
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn apply_git_write_deny_to_capability_set(
    caps: &mut CapabilitySet,
    entries: &[crate::git_write_deny::GitProtectedPath],
    writable_roots: &[PathBuf],
) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        render_git_write_deny_rules(entries, writable_roots)?.add_to(caps)?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (caps, entries, writable_roots);
    }
    Ok(())
}

/// Apply kernel-level deny rules for the given paths.
///
/// On macOS, adds Seatbelt read-deny and write-deny (incl. specific write sub-actions) rules.
/// On Linux, this is a no-op; callers must use bwrap bind-over for read-deny.
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn apply_deny_paths_to_capability_set(
    caps: &mut CapabilitySet,
    deny_paths: &[PathBuf],
) -> anyhow::Result<()> {
    if deny_paths.is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        // Every literal path a deny rule was emitted for, so explicit file caps colliding with a denied path can be removed for all alias forms too
        let mut rule_paths: Vec<PathBuf> = Vec::new();
        for path in deny_paths {
            let canonical = canonicalize_existing_prefix(path);
            // The base profile grants `(allow file-read* (subpath "/"))`, which matches every *literal* path
            // macOS reaches /tmp, /var, /etc via symlinks into /private, so denying only the canonical form is bypassable through the alias
            // Emit a deny for each alias form
            for form in macos_deny_aliases(path, &canonical) {
                let Some(escaped) = escape_seatbelt_path(&form) else {
                    // Fail CLOSED: a deny path we can't express as a Seatbelt filter would otherwise be silently unprotected
                    // The sandbox would still report active
                    // Erroring leaves apply() not applied, so the shell's macOS `!is_applied` guard refuses to start
                    // That matches Linux, where any failed bind fails closed
                    anyhow::bail!("cannot escape deny path {form:?} for Seatbelt");
                };
                // `literal` for files, `subpath` for dirs, both for a path that does not exist yet
                for filter in seatbelt_read_write_deny_filters(&escaped, &canonical) {
                    emit_seatbelt_deny(caps, &filter)?;
                }
                rule_paths.push(form);
            }
        }
        let _removed = caps.remove_exact_file_caps_for_paths(&rule_paths);
        tracing::info!(
            count = deny_paths.len(),
            "Applied Seatbelt deny rules for sandbox deny paths"
        );
    }

    #[cfg(target_os = "linux")]
    {
        let _ = caps;
        tracing::debug!(
            count = deny_paths.len(),
            "Linux deny paths require bwrap bind-over (applied at process re-exec)"
        );
    }

    Ok(())
}

/// Resolve deny path strings from a profile against the workspace.
///
/// Relative paths are joined with `workspace`; absolute paths are kept. Both drop `.` components.
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn resolve_deny_paths(workspace: &Path, deny: &[PathBuf]) -> Vec<PathBuf> {
    deny.iter()
        .map(|p| {
            if p.is_absolute() {
                without_cur_dir(p)
            } else {
                without_cur_dir(&workspace.join(p))
            }
        })
        .collect()
}

/// Drop `.` components (`./.env`, `a/./b`) so a deny path is spelled the way the kernel reports it.
/// Canonicalize the longest existing ancestor of `path` and re-append the rest, so a deny path that does not exist
/// yet under a symlinked parent still gets its resolved form (W-SEC-09). A path with no resolvable ancestor, or a tail
/// holding `..`, stays as written.
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(base) = dunce::canonicalize(cur) {
            return tail.iter().rev().fold(base, |acc, name| acc.join(name));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Seatbelt matches literal strings, so `<ws>/./.env` would never match a read of `<ws>/.env`.
/// `..` is kept: resolving it lexically could change the target through a symlink.
pub(crate) fn without_cur_dir(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Expand a leading `~` (`~` or `~/…`) to `home`, as the per-command policy does, so a
/// `sandbox.toml` deny entry like `~/.aws` or `~/secrets/**` means the home path and is not
/// anchored at the workspace. `~user`, entries without a home, and a home whose own path holds
/// a glob metacharacter (which would turn an exact entry into a pattern) are left as written.
pub(crate) fn expand_home(entry: &Path, home: Option<&Path>) -> PathBuf {
    let home = home.filter(|home| !is_glob(&home.to_string_lossy()));
    match (entry.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) if rest.as_os_str().is_empty() => home.to_path_buf(),
        (Ok(rest), Some(home)) => home.join(rest),
        _ => entry.to_path_buf(),
    }
}

/// Resolve, sort, and dedup a profile's deny list into the canonical set of paths to enforce.
/// Shared by the Seatbelt (profiles.rs) and bwrap (lib.rs) sites.
#[cfg(all(feature = "enforce", unix))]
pub(crate) fn effective_deny_paths(workspace: &Path, deny: &[PathBuf]) -> Vec<PathBuf> {
    let mut paths = resolve_deny_paths(workspace, deny);
    paths.sort();
    paths.dedup();
    paths
}

/// Resolve already-partitioned EXACT (non-glob) deny entries into bwrap bind strings: resolved against `workspace`, sorted, deduped, stringified.
/// The caller passes the exact slice from `partition_deny_entries`.
/// This is a Linux bwrap concern (macOS denies via Seatbelt, not path strings).
/// It is the exact-path parallel to glob's `expand_deny_globs`, so both deny resolutions live in `deny/`.
#[cfg(all(feature = "enforce", target_os = "linux"))]
pub(crate) fn exact_deny_path_strings(workspace: &Path, exact: &[PathBuf]) -> Vec<String> {
    // Spelled as the kernel resolves it (`..`, a linked folder, a link to the file itself): bwrap masks the resolved
    // place, and the startup check looks for the mount there
    let mut paths: Vec<String> = effective_deny_paths(workspace, exact)
        .iter()
        .map(|p| canonicalize_existing_prefix(p).display().to_string())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Only a directory itself on the deny list covers future children. Today's contents cannot prove that.
#[cfg(all(feature = "enforce", target_os = "linux"))]
pub(crate) fn compact_read_denies(paths: &mut Vec<String>) {
    paths.sort_unstable_by(|a, b| Path::new(a).cmp(Path::new(b)));
    paths.dedup();
    let mut directory: Option<PathBuf> = None;
    paths.retain(|name| {
        let path = Path::new(name);
        if path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return true;
        }
        if directory.as_ref().is_some_and(|dir| path.starts_with(dir)) {
            return false;
        }
        if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            directory = Some(path.to_owned());
        }
        true
    });
}

/// Whether a deny path should be treated as a directory (Seatbelt `subpath` / bwrap dir-bind) rather than a single file.
/// True for existing directories, false otherwise.
/// Shared by the macOS and Linux deny sites so the two cannot silently diverge.
///
/// A non-existent deny path is not a directory here, but the macOS rules emit both `literal` and
/// `subpath` for it (see `seatbelt_read_write_deny_filters`), so a directory created there later is covered.
#[cfg(unix)]
pub(crate) fn deny_path_is_dir(canonical: &Path) -> bool {
    canonical.is_dir()
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn missing_deny_path_yields_literal_and_subpath_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("not-yet");
        let escaped = missing.display().to_string();
        let filters = super::seatbelt_read_write_deny_filters(&escaped, &missing);
        assert_eq!(
            filters,
            vec![
                format!("(literal \"{escaped}\")"),
                format!("(subpath \"{escaped}\")")
            ]
        );
        let file = tmp.path().join("f");
        std::fs::write(&file, "x").unwrap();
        let escaped = file.display().to_string();
        assert_eq!(
            super::seatbelt_read_write_deny_filters(&escaped, &file),
            vec![format!("(literal \"{escaped}\")")]
        );
        let escaped = tmp.path().display().to_string();
        assert_eq!(
            super::seatbelt_read_write_deny_filters(&escaped, tmp.path()),
            vec![format!("(subpath \"{escaped}\")")]
        );
        let rules = super::render_write_deny_rules(&[(missing.clone(), false)], &[]).unwrap();
        let joined = rules.rules.join("\n");
        assert!(joined.contains("(subpath ") && joined.contains("(literal "));
    }

    // All tests here exercise enforce+unix paths; without the gate `super::*` is unused on `--no-default-features`
    #[cfg(all(feature = "enforce", unix))]
    use super::*;

    /// A hook source or server config that does not exist yet is denied in every letter case on a volume that compares
    /// names without case; an existing one keeps its on-disk spelling alone.
    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn a_missing_hook_source_is_denied_in_any_letter_case_where_the_volume_folds_case() {
        use crate::command::canonical::{VolumeRule, with_volume_rule};
        let tmp = tempfile::tempdir().unwrap();
        let entries = [(tmp.path().join("lsp.json"), false)];
        let render = |rule| {
            let rules = || render_hook_write_deny_rules(&entries, &[]).unwrap().rules;
            with_volume_rule(rule, rules)
        };
        let any_case = |rules: &[String]| {
            rules.iter().any(|rule| {
                rule.starts_with("(deny file-write-create (regex")
                    && rule.contains("/[lL][sS][pP]\\.[jJ][sS][oO][nN]")
            })
        };
        let folded = render(VolumeRule::Apfs);
        assert!(any_case(&folded), "{folded:?}");
        assert!(!any_case(&render(VolumeRule::Exact)));
        std::fs::write(&entries[0].0, "{}").unwrap();
        assert!(!any_case(&render(VolumeRule::Apfs)));
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn w_sec_09_future_deny_under_a_link_gets_the_resolved_form() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let denied = link.join("future").join("secret");
        let resolved = dunce::canonicalize(&real)
            .unwrap()
            .join("future")
            .join("secret");
        assert_eq!(canonicalize_existing_prefix(&denied), resolved);
        let rules = render_write_deny_rules(&[(denied.clone(), false)], &[]).unwrap();
        assert!(rules.paths.contains(&resolved), "{:?}", rules.paths);
        assert!(rules.paths.contains(&denied), "{:?}", rules.paths);
        let joined = rules.rules.join("\n");
        assert!(joined.contains(&resolved.display().to_string()), "{joined}");
    }

    #[test]
    #[cfg(all(feature = "enforce", target_os = "macos"))]
    fn ancestors_pin_under_writable_root_not_home() {
        let tmp = std::env::temp_dir().join(format!(
            "fuigo-anc-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let fuigo = tmp.join("fuigo");
        let sessions = fuigo.join("sessions");
        let leaf = sessions.join("extra-hooks");
        std::fs::create_dir_all(&leaf).unwrap();
        let ws = tmp.join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let roots = [fuigo.clone(), ws.clone()];
        let pin = ancestors_within_writable_roots(&leaf, &roots);
        assert!(
            pin.iter().any(|p| p == &sessions),
            "must pin sessions under FUIGO_HOME: {pin:?}"
        );
        assert!(
            pin.iter().any(|p| p == &fuigo),
            "must pin FUIGO_HOME grant root: {pin:?}"
        );
        assert!(
            !pin.iter().any(|p| p == &tmp),
            "must not pin above writable roots: {pin:?}"
        );

        let outside = tmp.join("outside").join("hooks");
        std::fs::create_dir_all(&outside).unwrap();
        let pin_out = ancestors_within_writable_roots(&outside, &roots);
        assert!(
            pin_out.is_empty(),
            "source outside writable roots: leaf-only: {pin_out:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn resolve_deny_paths_relative() {
        let ws = PathBuf::from("/tmp/project");
        let deny = vec![PathBuf::from(".env"), PathBuf::from("/etc/shadow")];
        let resolved = resolve_deny_paths(&ws, &deny);
        assert_eq!(resolved[0], PathBuf::from("/tmp/project/.env"));
        assert_eq!(resolved[1], PathBuf::from("/etc/shadow"));
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn resolve_deny_paths_drops_dot_components_in_the_spelling() {
        let ws = PathBuf::from("/tmp/project");
        let deny = vec![
            PathBuf::from("./.env"),
            PathBuf::from("src/./server.pem"),
            PathBuf::from("/etc/./shadow"),
            PathBuf::from("../sibling/.env"),
        ];
        let spelled: Vec<String> = resolve_deny_paths(&ws, &deny)
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            spelled,
            [
                "/tmp/project/.env",
                "/tmp/project/src/server.pem",
                "/etc/shadow",
                "/tmp/project/../sibling/.env",
            ]
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn expand_home_anchors_tilde_entries_at_home_only() {
        let home = Path::new("/home/u");
        let spell = |entry: &str, home: Option<&Path>| {
            expand_home(Path::new(entry), home)
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(spell("~", Some(home)), "/home/u");
        assert_eq!(spell("~/.aws", Some(home)), "/home/u/.aws");
        assert_eq!(spell("~/./.aws", Some(home)), "/home/u/.aws");
        assert_eq!(spell("~/secrets/**", Some(home)), "/home/u/secrets/**");
        assert_eq!(spell("~user/.aws", Some(home)), "~user/.aws");
        assert_eq!(spell(".env", Some(home)), ".env");
        assert_eq!(spell("~/.aws", None), "~/.aws");
        // A bracketed home would make the exact entry a pattern: keep it as written.
        assert_eq!(spell("~/.aws", Some(Path::new("/home/u[1]"))), "~/.aws");
    }

    #[test]
    #[cfg(all(feature = "enforce", unix))]
    fn macos_deny_aliases_keep_the_canonical_spelling_of_a_dotted_path() {
        let dotted = Path::new("/private/tmp/proj/./.env");
        let canonical = Path::new("/private/tmp/proj/.env");
        let spelled: Vec<String> = macos_deny_aliases(dotted, canonical)
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert!(
            spelled.iter().any(|p| p == "/private/tmp/proj/.env"),
            "canonical spelling missing from {spelled:?}"
        );
        assert!(
            spelled.iter().any(|p| p == "/tmp/proj/.env"),
            "alias of the canonical spelling missing from {spelled:?}"
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", target_os = "linux"))]
    fn exact_deny_path_strings_resolves_sorts_dedups() {
        let ws = PathBuf::from("/ws");
        // Already-partitioned exact entries (relative and absolute), with a duplicate
        let exact = vec![
            PathBuf::from("src/server.pem"),
            PathBuf::from(".env"),
            PathBuf::from("/etc/shadow"),
            PathBuf::from(".env"),
        ];
        let paths = exact_deny_path_strings(&ws, &exact);
        assert!(paths.iter().any(|p| p == "/ws/.env"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "/ws/src/server.pem"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "/etc/shadow"), "{paths:?}");
        // Sorted and deduped (the duplicate `.env` collapses to one)
        let mut sorted = paths.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(paths, sorted, "must be sorted and deduped: {paths:?}");
        assert!(
            !paths.iter().any(|p| p.contains('*')),
            "no globs: {paths:?}"
        );
    }

    #[test]
    #[cfg(all(feature = "enforce", target_os = "macos"))]
    fn seatbelt_escape_handles_quotes() {
        let p = Path::new("/tmp/foo\"bar");
        let escaped = escape_seatbelt_path(p).unwrap();
        assert!(escaped.contains("\\\""));
    }

    #[test]
    #[cfg(all(feature = "enforce", target_os = "macos"))]
    fn seatbelt_escape_rejects_control_chars() {
        assert!(escape_seatbelt_path(Path::new("/tmp/a\u{07}b")).is_none());
    }

    #[test]
    #[cfg(all(feature = "enforce", target_os = "macos"))]
    fn macos_deny_aliases_cover_private_symlink() {
        // A canonical /private/tmp denied path must also be denied via its /tmp alias
        // Otherwise the broad read-allow leaves it readable through the alias
        let canonical = Path::new("/private/tmp/proj/.env");
        let aliases = macos_deny_aliases(canonical, canonical);
        assert!(
            aliases.iter().any(|p| p == Path::new("/tmp/proj/.env")),
            "expected /tmp alias in {aliases:?}"
        );
        assert_eq!(
            toggle_private_prefix(Path::new("/tmp/proj/.env")),
            Some(PathBuf::from("/private/tmp/proj/.env"))
        );
        // Non-firmlink paths (e.g. home credential dirs) have no alias.
        assert_eq!(toggle_private_prefix(Path::new("/Users/x/.ssh")), None);
    }
}
