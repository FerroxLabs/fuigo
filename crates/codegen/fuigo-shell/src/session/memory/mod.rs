//! Memory system shim.
//!
//! The memory "core engine" now lives in the standalone `fuigo-memory` crate.
//! This module re-exports that crate's public API under the historical `crate::session::memory::*` paths.
//!
//! Only `hooks` stays here: it is session glue (depends on `crate::sampling` and `crate::session::helpers::session_compact`).

pub mod hooks;

pub use fuigo_memory::{
    EndpointScopedCredentials, MemoryBackendImpl, MemoryBackendParams, MemoryIndex, MemoryScope,
    MemorySearchSource, MemoryStorage, archive, backend, chunker, dream, dream_insights,
    dream_lock, embed_missing_chunks, embedding, index, init_sqlite_vec, mmr,
    noop_memory_observation_sink, query_expansion, schema, search, storage, text_utils, watcher,
};

use crate::config::MemoryDreamConfig;
use std::path::Path;

pub const PAGER_DREAM_META: &str = "fuigo/pagerDream";

pub(crate) fn pager_session(
    local_driver: bool,
    meta: Option<&agent_client_protocol::Meta>,
) -> bool {
    local_driver
        && meta.is_some_and(|m| {
            m.get("clientIdentifier").and_then(|v| v.as_str()) == Some("fuigo-pager")
                && m.get(PAGER_DREAM_META).and_then(|v| v.as_bool()) == Some(true)
                && !m.contains_key("envId")
                && !m.contains_key("fuigo/cloud_existing_workspace")
                && !m.contains_key("fuigo/cloud_server_id")
                && !m.contains_key("sessionKind")
                && !m.contains_key("session_kind")
                && m.get("fuigo/session")
                    .and_then(|v| v["kind"].as_str())
                    .is_none()
        })
}

const NOTICE: &str = "dream-notice-shown";

pub fn notice_shown(home: &Path) -> bool {
    let path = home.join(NOTICE);
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == 1)
        && std::fs::read(path).is_ok_and(|value| value == b"1")
}

#[allow(clippy::disallowed_methods)] // `dream-notice-shown` sits in the Fuigo home itself, not in a session folder
pub fn record_notice(home: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    fuigo_config::fs_atomic::write_atomically(&home.join(NOTICE), "1", Some(0o600))
}

pub(crate) fn after_notice(mut config: MemoryDreamConfig, home: &Path) -> MemoryDreamConfig {
    if notice_shown(home) {
        config.enabled |= config.pager_auto_default;
        config.insights |= config.pager_insights_default;
    }
    config
}

/// Whether a rule the dream suggests can be used, and if so whether it covers everything its tool does. Text that names
/// no tool parses as a rule for any tool, which no suggestion may be.
pub fn check_suggested_rule(rule: &str, action: &str) -> Option<bool> {
    use fuigo_workspace::permission::types::{RuleAction, ToolFilter};
    let action = match action {
        "allow" => RuleAction::Allow,
        "ask" => RuleAction::Ask,
        "deny" => RuleAction::Deny,
        _ => return None,
    };
    let parsed = fuigo_workspace::permission::rules::parse_permission_rule(rule, action).ok()?;
    if parsed.tool == ToolFilter::Any {
        return None;
    }
    Some(
        parsed
            .pattern
            .as_deref()
            .is_none_or(fuigo_workspace::permission::bash_glob_is_catchall),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dream_defaults_require_the_local_pager_and_a_saved_notice() {
        let home = tempfile::tempdir().unwrap();
        let config =
            crate::config::MemoryConfig::resolve(false, false, &toml::from_str("").unwrap(), None)
                .dream;
        let pager = json!({"clientIdentifier": "fuigo-pager", (PAGER_DREAM_META): true});
        let resolve = |local, meta: &serde_json::Value| {
            if pager_session(local, meta.as_object()) {
                after_notice(config, home.path())
            } else {
                config
            }
        };
        let before = resolve(true, &pager);
        assert!(!before.enabled && !before.insights);
        record_notice(home.path()).unwrap();
        let after = resolve(true, &pager);
        assert!(after.enabled && after.insights);
        for (local, meta) in [
            (false, pager.clone()),
            (true, json!({"clientIdentifier": "fuigo-pager"})),
            (
                true,
                json!({"clientIdentifier": "fuigo-shell", (PAGER_DREAM_META): true}),
            ),
            (
                true,
                json!({"clientIdentifier": "fuigo-pager", (PAGER_DREAM_META): true, "sessionKind": "headless"}),
            ),
            (
                true,
                json!({"clientIdentifier": "fuigo-pager", (PAGER_DREAM_META): true, "envId": "remote"}),
            ),
        ] {
            let other = resolve(local, &meta);
            assert!(!other.enabled && !other.insights);
        }
    }

    #[test]
    fn dream_explicit_choices_survive_the_notice() {
        let home = tempfile::tempdir().unwrap();
        record_notice(home.path()).unwrap();
        for (settings, enabled, insights) in [
            ("enabled = true", true, true),
            ("insights = true", true, true),
            ("enabled = false", false, false),
            ("insights = false", false, false),
            ("enabled = true\ninsights = false", true, false),
            ("enabled = false\ninsights = true", false, true),
        ] {
            let raw = toml::from_str(&format!("[memory.dream]\n{settings}")).unwrap();
            let config = crate::config::MemoryConfig::resolve(false, false, &raw, None).dream;
            let resolved = after_notice(config, home.path());
            assert_eq!((resolved.enabled, resolved.insights), (enabled, insights));
        }
    }
}
