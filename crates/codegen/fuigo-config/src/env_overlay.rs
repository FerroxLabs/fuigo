//! `FUIGO_CONFIG` / `FUIGO_CONFIG_PATH` config overlay resolution.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::loader::{
    apply_version_overrides_with_registered, expand_env_vars_in_toml, normalize_config_layer,
};

/// Inline config overlay: a JSON object.
pub const FUIGO_CONFIG_ENV: &str = "FUIGO_CONFIG";

/// Path to an additional JSON or TOML config-overlay file (read by extension).
pub const FUIGO_CONFIG_PATH_ENV: &str = "FUIGO_CONFIG_PATH";

/// Hard cap on a `FUIGO_CONFIG_PATH` overlay read.
/// Matches the untrusted-config read cap in `managed_text` (`MAX_CONFIG_BYTES`, also 4 MiB).
/// A huge file, or a special node like `/dev/zero`, must never stall or OOM the agent, so the read is bounded.
/// An over-cap or non-regular file falls through to no overlay, the same as the unreadable-path handling.
const MAX_OVERLAY_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
enum OverlayFormat {
    Json,
    Toml,
}

/// Which env var supplied the resolved overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlaySource {
    Inline,
    Path(PathBuf),
}

/// A resolved overlay for the merge and for `fuigo inspect`.
#[derive(Debug, Clone)]
pub struct ResolvedOverlay {
    pub source: OverlaySource,
    pub sections: Vec<String>,
    pub value: toml::Value,
}

/// One entry of an overlay's `permission.deny`, as written: no environment variable is expanded in it, because a
/// refusal shows the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayDeny {
    /// The variable the overlay came from, and the entry's place in the list.
    pub source: &'static str,
    pub at: usize,
    /// `None` when the entry is not a string.
    pub rule: Option<String>,
}

/// The overlays' deny entries, and what was lost on the way to them, as they were when this process started.
static AT_START: LazyLock<(Vec<OverlayDeny>, Vec<String>)> = LazyLock::new(|| {
    let (inline, path) = env_overlay_inputs();
    let mut lost = Vec::new();
    let denies = deny_entries(inline.as_deref(), path.as_deref(), &mut lost);
    (denies, lost)
});

/// The deny entries of both overlays (`FUIGO_CONFIG_PATH` adds its own even when `FUIGO_CONFIG` wins). They only tighten,
/// so an untrusted file may carry them. Read once: `main` calls this before anything runs, and a later change of the file
/// does nothing until the next start.
pub fn overlay_denies() -> &'static [OverlayDeny] {
    &AT_START.0
}

fn deny_entries(
    inline: Option<&str>,
    path: Option<&Path>,
    lost: &mut Vec<String>,
) -> Vec<OverlayDeny> {
    let inline = inline.and_then(|raw| parse_inline(raw, lost));
    let file = path.and_then(|path| parse_file(path, lost));
    let mut entries = Vec::new();
    for (source, overlay) in [(FUIGO_CONFIG_ENV, inline), (FUIGO_CONFIG_PATH_ENV, file)] {
        let list = overlay.map(|mut overlay| take_denies(&mut overlay, source, lost));
        for (at, entry) in list.into_iter().flatten().enumerate() {
            let rule = entry.as_str().map(str::to_owned);
            entries.push(OverlayDeny { source, at, rule });
        }
    }
    entries
}

/// Take every `permission.deny` out of `overlay` and return the top-level list. One that is no list, or that sits in a
/// `version_overrides` patch, does not count and is lost.
fn take_denies(
    overlay: &mut toml::Value,
    source: &str,
    lost: &mut Vec<String>,
) -> Vec<toml::Value> {
    let take = |table: &mut toml::Value| {
        let permission = table.get_mut("permission")?.as_table_mut()?;
        permission.remove("deny")
    };
    let patches = overlay.get_mut("version_overrides");
    let patches = patches.and_then(toml::Value::as_array_mut);
    for (i, patch) in patches.into_iter().flatten().enumerate() {
        if take(patch).is_some() {
            lost.push(format!("{source} version_overrides[{i}].permission.deny"));
        }
    }
    match take(overlay) {
        Some(toml::Value::Array(list)) => return list,
        Some(_) => lost.push(format!("{source} permission.deny")),
        None => {}
    }
    Vec::new()
}

/// What the overlays lose, by variable and key path, never by value. Deny rules that do not parse are not among them.
pub fn overlay_losses() -> Vec<String> {
    let (inline, path) = env_overlay_inputs();
    let mut now = Vec::new();
    // Both sources can lose keys even when inline wins the merge.
    if let Some(inline) = inline {
        let _ = resolve_inline_overlay(&inline, &mut now);
    }
    if let Some(path) = path {
        let _ = resolve_path_overlay(&path, &mut now);
    }
    let mut lost = AT_START.1.clone();
    now.retain(|key| !lost.contains(key));
    lost.append(&mut now);
    lost.sort_unstable();
    lost
}

fn env_overlay_inputs() -> (Option<String>, Option<PathBuf>) {
    let inline = match std::env::var_os(FUIGO_CONFIG_ENV) {
        Some(raw) => match raw.into_string() {
            Ok(s) => Some(s),
            Err(_) => {
                tracing::warn!("FUIGO_CONFIG is not valid UTF-8; ignoring the overlay");
                None
            }
        },
        None => None,
    };
    let path = std::env::var_os(FUIGO_CONFIG_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    (inline, path)
}

pub(crate) fn load_env_overlay() -> Option<toml::Value> {
    let (inline, path) = env_overlay_inputs();
    let (overlay, source, sections) =
        resolve_overlay_detailed(inline.as_deref(), path.as_deref(), &mut Vec::new())?;
    let source_label = match source {
        OverlaySource::Inline => FUIGO_CONFIG_ENV,
        OverlaySource::Path(_) => FUIGO_CONFIG_PATH_ENV,
    };
    tracing::trace!(
        source = source_label,
        ?sections,
        "resolved FUIGO_CONFIG overlay"
    );
    Some(overlay)
}

/// The resolved overlay for `fuigo inspect`.
pub fn resolved_env_overlay() -> Option<ResolvedOverlay> {
    let (inline, path) = env_overlay_inputs();
    let (value, source, sections) =
        resolve_overlay_detailed(inline.as_deref(), path.as_deref(), &mut Vec::new())?;
    Some(ResolvedOverlay {
        source,
        sections,
        value,
    })
}

fn resolve_overlay_detailed(
    inline: Option<&str>,
    path: Option<&Path>,
    lost: &mut Vec<String>,
) -> Option<(toml::Value, OverlaySource, Vec<String>)> {
    // Inline (`FUIGO_CONFIG`) wins only when it fully succeeds
    // When it is absent, empty, or rejected at any stage (parse, `$VAR` expand, version_overrides, normalize), fall through to the path candidate
    // That way a valid file is never skipped because of a bad inline value
    if let Some(inline) = inline
        && let Some(resolved) = resolve_inline_overlay(inline, lost)
    {
        return Some(resolved);
    }
    resolve_path_overlay(path?, lost)
}

#[cfg(test)]
fn resolve_overlay(inline: Option<&str>, path: Option<&Path>) -> Option<toml::Value> {
    resolve_overlay_detailed(inline, path, &mut Vec::new()).map(|(value, _, _)| value)
}

/// The inline candidate as written; `None` (and lost, unless it is empty) when it does not parse.
fn parse_inline(inline: &str, lost: &mut Vec<String>) -> Option<toml::Value> {
    let trimmed = inline.trim();
    if trimmed.is_empty() {
        return None;
    }
    let overlay = parse_overlay(trimmed, OverlayFormat::Json, FUIGO_CONFIG_ENV);
    if overlay.is_none() {
        lost.push(format!("all of {FUIGO_CONFIG_ENV}"));
    }
    overlay
}

/// The `FUIGO_CONFIG_PATH` candidate as written; `None` (and lost) when it cannot be read or does not parse.
fn parse_file(path: &Path, lost: &mut Vec<String>) -> Option<toml::Value> {
    let format = match path.extension() {
        Some(ext) if ext.eq_ignore_ascii_case("json") => OverlayFormat::Json,
        _ => OverlayFormat::Toml,
    };
    let overlay = read_capped_overlay_file(path)
        .and_then(|raw| parse_overlay(&raw, format, FUIGO_CONFIG_PATH_ENV));
    if overlay.is_none() {
        lost.push(format!("all of {FUIGO_CONFIG_PATH_ENV}"));
    }
    overlay
}

/// Parse and run the full pipeline for the inline candidate.
/// Returns `None` when the value is empty, fails to parse, is rejected during post-processing, or reduces to an empty table.
/// The caller then falls through to the path.
/// Emptiness is decided by [`finalize_overlay`], after `$VAR` expand, `version_overrides`, campaign stripping, and normalize.
/// An inline object that carries only stripped keys (for example `version_overrides` or `[[campaigns]]`) does not count as a usable overlay.
fn resolve_inline_overlay(
    inline: &str,
    lost: &mut Vec<String>,
) -> Option<(toml::Value, OverlaySource, Vec<String>)> {
    let overlay = parse_inline(inline, lost)?;
    finalize_overlay(overlay, FUIGO_CONFIG_ENV, OverlaySource::Inline, lost)
}

/// Read, parse, and run the full pipeline for the `FUIGO_CONFIG_PATH` candidate.
fn resolve_path_overlay(
    path: &Path,
    lost: &mut Vec<String>,
) -> Option<(toml::Value, OverlaySource, Vec<String>)> {
    let overlay = parse_file(path, lost)?;
    let source = OverlaySource::Path(path.to_path_buf());
    finalize_overlay(overlay, FUIGO_CONFIG_PATH_ENV, source, lost)
}

/// Read `FUIGO_CONFIG_PATH` with a hard byte cap ([`MAX_OVERLAY_BYTES`]).
/// Returns `None` when the path is missing, unreadable, not a regular file (a fifo, `/dev/zero`), or over the cap.
/// The caller then falls through to no overlay.
/// It never logs file content.
fn read_capped_overlay_file(path: &Path) -> Option<String> {
    use std::io::Read;

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "FUIGO_CONFIG_PATH is unreadable; ignoring the overlay");
            return None;
        }
    };
    // Reject special nodes (fifos, `/dev/zero`, ...) before reading: their reported length is meaningless and they can stream without end
    match file.metadata() {
        Ok(meta) if !meta.file_type().is_file() => {
            tracing::warn!(path = %path.display(), "FUIGO_CONFIG_PATH is not a regular file; ignoring the overlay");
            return None;
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "FUIGO_CONFIG_PATH is unreadable; ignoring the overlay");
            return None;
        }
    }
    // Bounded read: cap + 1 so an exactly-at-cap file still parses while an over-cap file is detected and refused
    // `take` also guards a regular file that grows between the metadata check and the read
    let mut raw = String::new();
    if let Err(e) = file.take(MAX_OVERLAY_BYTES + 1).read_to_string(&mut raw) {
        tracing::warn!(path = %path.display(), error = %e, "FUIGO_CONFIG_PATH is unreadable; ignoring the overlay");
        return None;
    }
    if raw.len() as u64 > MAX_OVERLAY_BYTES {
        tracing::warn!(path = %path.display(), max = MAX_OVERLAY_BYTES, "FUIGO_CONFIG_PATH exceeds the max overlay size; ignoring the overlay");
        return None;
    }
    Some(raw)
}

/// Post-parse pipeline and the single overlay choke point; both [`resolve_inline_overlay`] and [`resolve_path_overlay`] call it.
/// It takes the deny list out ([`overlay_denies`] reads it as written), expands `$VAR`s and applies this layer's `version_overrides`.
/// It then confines the overlay to [`crate::config_override::OVERLAY_ALLOW_PATHS`], adds the keys that dropped to `lost`, and normalizes it.
/// Fail-closed: the overlay carries only soft tables and leaves, everything else is dropped.
/// The allowlist runs after `version_overrides`, so a patch cannot re-inject a non-allowlisted table.
///
/// Returns `None` when the candidate is rejected (`version_overrides` fails) or finalizes to an empty table (no allowlisted key, for example).
/// The caller then falls through to the next source instead of counting this as a set-but-empty layer.
/// This is the single place emptiness is decided.
/// The `version_overrides` warning is redacted and secret-free (via [`crate::version_overrides::VersionOverrideError::redacted`]).
fn finalize_overlay(
    mut overlay: toml::Value,
    source_label: &str,
    source: OverlaySource,
    lost: &mut Vec<String>,
) -> Option<(toml::Value, OverlaySource, Vec<String>)> {
    // [`AT_START`] has them, as written, and names the ones that do not count
    take_denies(&mut overlay, source_label, &mut Vec::new());
    // P118 round 3 (N6): the inline value is the user's own environment; a file named by FUIGO_CONFIG_PATH is judged
    // like any other file (an allowlisted user-level file, or untrusted), and an untrusted one may not name the saved key.
    let untrusted_file = match &source {
        OverlaySource::Path(p) => Some(p.display().to_string())
            .filter(|_| !crate::key_naming::source_may_name_saved_key(p)),
        OverlaySource::Inline => None,
    };
    if let Some(label) = &untrusted_file {
        let refused = crate::key_naming::refuse_key_references_in_toml(&mut overlay, label);
        crate::key_naming::report_refusals(&refused);
    }
    expand_env_vars_in_toml(&mut overlay);
    if let Some(label) = &untrusted_file {
        let refused = crate::key_naming::refuse_key_references_in_toml(&mut overlay, label);
        crate::key_naming::report_refusals(&refused);
    }
    if let Err(e) = apply_version_overrides_with_registered(&mut overlay) {
        tracing::warn!(source = source_label, error = %e, "config overlay `version_overrides` failed to apply; ignoring this overlay candidate");
        lost.push(format!("all of {source_label}"));
        return None;
    }
    if let Some(label) = &untrusted_file {
        let refused = crate::key_naming::refuse_key_references_in_toml(&mut overlay, label);
        crate::key_naming::report_refusals(&refused);
    }
    if let Some(table) = overlay.as_table_mut() {
        let dropped = crate::config_override::retain_overlay_allowed(table);
        lost.extend(dropped.iter().map(|key| format!("{source_label} {key}")));
    }
    normalize_config_layer(&mut overlay);
    let mut sections: Vec<String> = overlay
        .as_table()
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default();
    sections.sort_unstable();
    if sections.is_empty() {
        return None;
    }
    Some((overlay, source, sections))
}

fn parse_overlay(raw: &str, format: OverlayFormat, source: &str) -> Option<toml::Value> {
    let value = match format {
        OverlayFormat::Json => {
            let mut json: serde_json::Value = match serde_json::from_str(raw) {
                Ok(json) => json,
                Err(_) => {
                    tracing::warn!(
                        source,
                        "config overlay is not valid JSON; ignoring the overlay"
                    );
                    return None;
                }
            };
            strip_json_nulls(&mut json);
            match toml::Value::try_from(json) {
                Ok(v) => v,
                Err(_) => {
                    tracing::warn!(
                        source,
                        "config overlay JSON is not representable as TOML; ignoring the overlay"
                    );
                    return None;
                }
            }
        }
        OverlayFormat::Toml => match toml::from_str::<toml::Value>(raw) {
            Ok(v) => v,
            Err(_) => {
                tracing::warn!(
                    source,
                    "config overlay is not valid TOML; ignoring the overlay"
                );
                return None;
            }
        },
    };
    if !value.is_table() {
        tracing::warn!(
            source,
            "config overlay is not a table; ignoring the overlay"
        );
        return None;
    }
    Some(value)
}

fn strip_json_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            for v in map.values_mut() {
                strip_json_nulls(v);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                strip_json_nulls(item);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

#[cfg(test)]
#[path = "env_overlay_tests.rs"]
mod tests;
