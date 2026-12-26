//! Mirror types for the leader "session roster" wire format.
//!
//! The leader process hosts session actors and exposes a roster API the pager consumes in leader mode (FleetView dashboard):
//!
//! - Request/response `fuigo/sessions/list` parses into [`RosterListResponse`].
//! - Broadcast notification `fuigo/sessions/changed` parses into [`RosterChanged`].
//!
//! These structs mirror the producer-side wire format (camelCase JSON, snake_case activity enum).
//! They are deserialize-only: the pager never produces them.

use serde::Deserialize;

pub use fuigo_peer::RosterActivity;

pub use fuigo_shell::session::persistence::{SessionOwner, session_owner};

#[cfg(test)]
#[path = "session_owner_tests.rs"]
mod session_owner_tests;

/// Origin of a roster entry (local leader vs. a remote host). We don't render origin yet, but must parse it without failing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RosterOrigin {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub host: Option<String>,
}

/// A single session in the leader roster.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RosterEntry {
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub is_worktree: bool,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub yolo: bool,
    pub activity: RosterActivity,
    /// Ultra-short summary of the session's most recent turn, shown as the row's secondary line.
    #[serde(default)]
    pub last_turn_summary: Option<String>,
    #[serde(default)]
    pub resident: bool,
    #[serde(default)]
    pub last_change_unix_ms: i64,
    #[serde(default)]
    pub origin: RosterOrigin,
}

/// Response to `fuigo/sessions/list`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RosterListResponse {
    #[serde(default)]
    pub sessions: Vec<RosterEntry>,
}

/// Broadcast payload for `fuigo/sessions/changed`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RosterChanged {
    #[serde(default)]
    pub upserted: Vec<RosterEntry>,
    #[serde(default)]
    pub removed: Vec<String>,
}

/// Parse an `fuigo/sessions/list` ext-response body into a [`RosterListResponse`].
///
/// The agent answers through `ExtMethodResult::success(..).to_ext_response()`, which wraps the payload as `{ "result": { "sessions": [...] } }`.
/// A bare `{ "sessions": [...] }` body (no envelope) is tolerated too.
/// Unwrap `result` first: `sessions` is `#[serde(default)]` and unknown keys are ignored, so parsing the wrapped body yields an empty roster.
pub fn parse_roster_list_response(body: &str) -> Option<RosterListResponse> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let payload = value.get("result").unwrap_or(&value);
    serde_json::from_value::<RosterListResponse>(payload.clone()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a representative agent-side roster entry with every field set to a non-default value so the round-trip exercises name/case mapping.
    fn agent_entry() -> fuigo_shell::agent::roster::RosterEntry {
        use fuigo_shell::agent::roster as agent;
        agent::RosterEntry {
            session_id: "sess-abc".to_string(),
            title: Some("Fix the roster".to_string()),
            cwd: "/repo/worktree".to_string(),
            is_worktree: true,
            model_id: Some("grok-4".to_string()),
            reasoning_effort: None,
            yolo: true,
            activity: agent::RosterActivity::Working,
            last_turn_summary: Some("Fixed the roster merge".to_string()),
            resident: true,
            last_change_unix_ms: 1_725_000_000_123,
            origin: agent::RosterOrigin::Local,
        }
    }

    /// Serialize the agent's `RosterListResponse` exactly as `handle_roster_list` does and confirm the pager recovers the session.
    ///
    /// Reproduces the production bug: a direct `from_str::<RosterListResponse>` on the enveloped body silently succeeds with an empty roster.
    /// The `naive` assertion below pins that trap; `parse_roster_list_response` must unwrap `result` first.
    #[test]
    fn roster_list_response_survives_result_envelope() {
        use fuigo_shell::agent::roster as agent;
        use fuigo_shell::session::ExtMethodResult;

        let agent_resp = agent::RosterListResponse {
            sessions: vec![agent_entry()],
        };

        // Exact wire bytes the agent emits for `fuigo/sessions/list`.
        let ext_response = ExtMethodResult::success(agent_resp)
            .to_ext_response()
            .expect("agent serializes the roster response");
        let body: &str = ext_response.0.get();
        assert!(
            body.contains("\"result\""),
            "agent wraps the payload in a `result` envelope: {body}"
        );

        // Repro of the original bug mechanism: a naive direct deserialize of the wrapped body succeeds but drops every session
        let naive: RosterListResponse =
            serde_json::from_str(body).expect("naive parse succeeds (that is the trap)");
        assert!(
            naive.sessions.is_empty(),
            "naive direct parse silently drops sessions from the envelope"
        );

        // The fixed parser unwraps `result` first and recovers the session.
        let parsed = parse_roster_list_response(body).expect("fixed parser must parse");
        assert_eq!(
            parsed.sessions.len(),
            1,
            "session must survive the `result` envelope"
        );
        let e = &parsed.sessions[0];
        assert_eq!(e.session_id, "sess-abc");
        assert_eq!(e.title.as_deref(), Some("Fix the roster"));
        assert_eq!(e.cwd, "/repo/worktree");
        assert!(e.is_worktree);
        assert_eq!(e.model_id.as_deref(), Some("grok-4"));
        assert!(e.yolo);
        assert_eq!(e.activity, RosterActivity::Working);
        assert_eq!(
            e.last_turn_summary.as_deref(),
            Some("Fixed the roster merge")
        );
        assert!(e.resident);
        assert_eq!(e.last_change_unix_ms, 1_725_000_000_123);
        assert_eq!(e.origin.kind, "local");
    }

    /// A bare `{ "sessions": [...] }` body (no `result` envelope) must still parse; the parser tolerates both shapes.
    #[test]
    fn roster_list_response_parses_bare_body() {
        let body = r#"{"sessions":[{"sessionId":"s1","cwd":"/x","isWorktree":false,"yolo":false,"activity":"idle","resident":true,"lastChangeUnixMs":7,"origin":{"kind":"local"}}]}"#;
        let parsed = parse_roster_list_response(body).expect("bare body parses");
        assert_eq!(parsed.sessions.len(), 1);
        assert_eq!(parsed.sessions[0].session_id, "s1");
    }

    /// Round-trip for `fuigo/sessions/changed`: serialize the agent's `RosterChanged` as `emit_roster_changed` does (bare params, no envelope).
    /// The pager's `RosterChanged` must recover `upserted`, `removed`, and the nested entry fields (camelCase).
    #[test]
    fn roster_changed_round_trips() {
        use fuigo_shell::agent::roster as agent;

        let agent_changed = agent::RosterChanged {
            upserted: vec![agent_entry()],
            removed: vec!["sess-gone".to_string()],
        };
        // `emit_roster_changed` serializes the bare payload (no envelope).
        let params = serde_json::to_string(&agent_changed).expect("serialize RosterChanged");

        let parsed: RosterChanged =
            serde_json::from_str(&params).expect("pager parses the broadcast params");
        assert_eq!(parsed.upserted.len(), 1, "upserted entry must survive");
        assert_eq!(parsed.upserted[0].session_id, "sess-abc");
        assert_eq!(parsed.upserted[0].activity, RosterActivity::Working);
        assert_eq!(parsed.removed, vec!["sess-gone".to_string()]);
    }
}

pub(crate) type Registry = Vec<(fuigo_peer::HostId, fuigo_shell::agent::HostRoster)>;

#[derive(Debug)]
pub(crate) struct Remote {
    pub address: fuigo_peer::Address,
    pub entry: RosterEntry,
    pub pid: Option<u32>,
    pub pending: Option<String>,
    pub repo: Option<(String, String)>,
}

pub(crate) fn remote_rows(hosts: Registry) -> std::collections::HashMap<String, Remote> {
    use fuigo_peer::roster_text;
    use fuigo_shell::agent::HostRoster;
    let mut live = std::collections::HashMap::new();
    for (host, answer) in hosts {
        let mut add = |address: fuigo_peer::Address,
                       session_id: String,
                       title: String,
                       row: Option<fuigo_peer::RosterRow>| {
            if address.host_id() != host.as_str() || address.session_id() != session_id {
                return;
            }
            let title = if title.trim().is_empty() {
                &session_id
            } else {
                &title
            };
            let entry = RosterEntry {
                session_id: session_id.clone(),
                title: Some(roster_text(title, 200)),
                cwd: row
                    .as_ref()
                    .map(|r| roster_text(&r.cwd, 1024))
                    .unwrap_or_default(),
                is_worktree: row.as_ref().is_some_and(|r| r.is_worktree),
                model_id: row.as_ref().and_then(|r| r.model_id.clone()),
                yolo: false,
                activity: row.as_ref().map_or(RosterActivity::Idle, |r| r.activity),
                last_turn_summary: row
                    .as_ref()
                    .and_then(|r| r.last_turn_summary.as_ref().map(|s| roster_text(s, 200))),
                resident: true,
                last_change_unix_ms: row.as_ref().map_or(0, |r| r.last_change_unix_ms),
                origin: RosterOrigin {
                    kind: "registry".into(),
                    host: None,
                },
            };
            live.entry(session_id).or_insert(Remote {
                address,
                entry,
                pid: row.as_ref().map(|r| r.pid),
                pending: row
                    .as_ref()
                    .and_then(|r| r.pending.as_ref().map(|s| roster_text(s, 200))),
                repo: row.and_then(|r| {
                    r.repo_key
                        .map(|key| (key, roster_text(&r.repo_name.unwrap_or_default(), 128)))
                }),
            });
        };
        match answer {
            HostRoster::Rows(rows) => {
                for mut row in rows {
                    add(
                        row.address.clone(),
                        std::mem::take(&mut row.session_ref),
                        std::mem::take(&mut row.title),
                        Some(row),
                    );
                }
            }
            HostRoster::Legacy(rows) => {
                for row in rows {
                    add(row.address, row.session_ref, row.name, None);
                }
            }
        }
    }
    live
}

pub(crate) fn remote_tail(home: &std::path::Path, id: &str, cwd: &str) -> Vec<String> {
    use agent_client_protocol::{ContentBlock, SessionUpdate};
    use fuigo_shell::session::storage::{
        ReplayPathHint, ReplayedUpdate, stream_replay_updates_at_hinted,
    };
    let mut tail = std::collections::VecDeque::with_capacity(40);
    let child_cwd = fuigo_paths::path_from_key(cwd);
    let hint = ReplayPathHint {
        child_cwd: Some(&child_cwd),
        ..Default::default()
    };
    let result = stream_replay_updates_at_hinted(id, home, hint, |update| {
        let ReplayedUpdate::Acp(update, _) = update else {
            return;
        };
        let (role, text) = match update {
            SessionUpdate::UserMessageChunk(c) | SessionUpdate::AgentMessageChunk(c) => {
                let ContentBlock::Text(t) = c.content else {
                    return;
                };
                ("", t.text)
            }
            SessionUpdate::ToolCall(t) => ("Tool · ", t.title),
            _ => return,
        };
        if tail.len() == 40 {
            tail.pop_front();
        }
        tail.push_back(format!("{role}{}", fuigo_peer::roster_text(&text, 2048)));
    });
    if result.is_err() {
        return vec!["Transcript unavailable".into()];
    }
    tail.into()
}

pub(crate) fn sync_seen(
    store: &mut Option<fuigo_dashboard_store::WorkspaceStore>,
    marks: std::collections::HashMap<String, i64>,
    grouping: Option<crate::views::dashboard::Grouping>,
) -> Result<std::collections::HashMap<String, i64>, fuigo_dashboard_store::StoreError> {
    use crate::views::dashboard::Grouping;
    use fuigo_dashboard_store::{Grouping as Stored, SessionId, WorkspaceStore, default_db_path};
    let store = match store {
        Some(s) => s,
        None => store.insert(WorkspaceStore::open(&default_db_path(
            &fuigo_config::fuigo_home(),
        ))?),
    };
    if let Some(grouping) = grouping {
        store.set_grouping(&match grouping {
            Grouping::State => Stored::State,
            Grouping::Directory => Stored::Directory,
            Grouping::Repo => Stored::Repo,
        })?;
    }
    if !marks.is_empty() {
        let marks: Vec<_> = marks
            .into_iter()
            .filter_map(|(id, change)| Some((SessionId::new(id).ok()?, change)))
            .collect();
        store.mark_seen(&marks)?;
    }
    Ok(store
        .seen()?
        .into_iter()
        .map(|(id, change)| (id.as_ref().to_owned(), change))
        .collect())
}
