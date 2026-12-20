use super::{
    RecentSessionSelection, RelocationError, RelocationView,
    most_recent_local_summary_for_cwd_in_root, most_recent_local_summary_for_cwd_in_view,
    read_summary_from_dir, recent_local_summaries_for_cwd_in_view,
    resumed_session_sandbox_profile_in_root,
};
use std::{fs, io};
use tempfile::TempDir;

/// Write a session summary under the *encoded* cwd dir (matching how the resume helpers locate sessions).
/// `sandbox_profile` is included only when `Some`, mirroring older summaries that predate the field.
fn write_session(
    root: &std::path::Path,
    cwd: &str,
    session_id: &str,
    updated_at: &str,
    last_active_at: Option<&str>,
    sandbox_profile: Option<&str>,
    hidden: bool,
) {
    let encoded = crate::util::fuigo_home::encode_cwd_dirname(cwd);
    let dir = root.join(&encoded).join(session_id);
    fs::create_dir_all(&dir).unwrap();
    // A used, titled session: a 0-message untitled summary is an unused husk that most-recent
    // resolution now skips (see `Summary::is_unused_optimistic_husk`)
    let mut summary = serde_json::json!({
        "info": { "id": session_id, "cwd": cwd },
        "session_summary": session_id,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": updated_at,
        "num_messages": 1,
        "current_model_id": "grok-3",
    });
    if let Some(la) = last_active_at {
        summary["last_active_at"] = serde_json::Value::String(la.to_string());
    }
    if let Some(profile) = sandbox_profile {
        summary["sandbox_profile"] = serde_json::Value::String(profile.to_string());
    }
    if hidden {
        summary["hidden"] = serde_json::Value::Bool(true);
    }
    fs::write(dir.join("summary.json"), summary.to_string()).unwrap();
}

#[test]
fn explicit_id_returns_persisted_profile() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    write_session(
        &root,
        "/work/a",
        "sess-1",
        "2026-01-01T00:00:00Z",
        None,
        Some("strict"),
        false,
    );

    assert_eq!(
        resumed_session_sandbox_profile_in_root(Some("sess-1"), None, &root),
        Some("strict".to_string())
    );
}

#[test]
fn explicit_id_without_persisted_profile_is_none() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    // Older session, created before the field existed.
    write_session(
        &root,
        "/work/a",
        "sess-old",
        "2026-01-01T00:00:00Z",
        None,
        None,
        false,
    );

    assert_eq!(
        resumed_session_sandbox_profile_in_root(Some("sess-old"), None, &root),
        None
    );
}

#[test]
fn explicit_remote_id_resolves_local_child_profile() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/remote";
    // A remote session restored into a local child: the child has a fresh id and records the remote id as `parent_session_id`
    let encoded = crate::util::fuigo_home::encode_cwd_dirname(cwd);
    let dir = root.join(&encoded).join("local-child");
    fs::create_dir_all(&dir).unwrap();
    let summary = serde_json::json!({
        "info": { "id": "local-child", "cwd": cwd },
        "session_summary": "",
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "num_messages": 0,
        "current_model_id": "grok-3",
        "parent_session_id": "remote-xyz",
        "sandbox_profile": "workspace",
    });
    fs::write(dir.join("summary.json"), summary.to_string()).unwrap();

    // No session dir is named "remote-xyz"; resolve via the child (cwd-scoped).
    assert_eq!(
        resumed_session_sandbox_profile_in_root(Some("remote-xyz"), Some(cwd), &root),
        Some("workspace".to_string())
    );
    // Without a cwd the child can't be located, so the lookup returns None
    assert_eq!(
        resumed_session_sandbox_profile_in_root(Some("remote-xyz"), None, &root),
        None
    );
}

#[test]
fn empty_or_missing_id_and_no_cwd_is_none() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    assert_eq!(
        resumed_session_sandbox_profile_in_root(Some(""), None, &root),
        None
    );
    assert_eq!(
        resumed_session_sandbox_profile_in_root(None, None, &root),
        None
    );
}

#[test]
fn most_recent_cwd_picks_latest_session_profile() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "older",
        "2026-01-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    write_session(
        &root,
        cwd,
        "newer",
        "2026-06-01T00:00:00Z",
        None,
        Some("off"),
        false,
    );

    assert_eq!(
        most_recent_local_summary_for_cwd_in_root(cwd, &root)
            .unwrap()
            .info
            .id
            .0
            .to_string(),
        "newer"
    );
    assert_eq!(
        resumed_session_sandbox_profile_in_root(None, Some(cwd), &root),
        Some("off".to_string())
    );
}

#[test]
fn most_recent_cwd_skips_corrupt_summary() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "valid",
        "2026-06-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    let corrupt_dir = root
        .join(crate::util::fuigo_home::encode_cwd_dirname(cwd))
        .join("corrupt");
    fs::create_dir_all(&corrupt_dir).unwrap();
    fs::write(corrupt_dir.join("summary.json"), b"not-json").unwrap();

    let picked = most_recent_local_summary_for_cwd_in_root(cwd, &root).unwrap();
    assert_eq!(picked.info.id.0.as_ref(), "valid");
}

#[test]
fn most_recent_cwd_skips_raced_not_found() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "valid",
        "2026-06-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    write_session(
        &root,
        cwd,
        "removed",
        "2026-07-01T00:00:00Z",
        None,
        Some("strict"),
        false,
    );
    let view = RelocationView::load_for_sessions_root(&root).unwrap();

    let picked = most_recent_local_summary_for_cwd_in_view(
        cwd,
        &view,
        |session_dir| {
            if session_dir.ends_with("removed") {
                Err(RelocationError::Io {
                    operation: "read",
                    path: session_dir.join("summary.json"),
                    source: io::Error::new(io::ErrorKind::NotFound, "injected"),
                })
            } else {
                read_summary_from_dir(session_dir)
            }
        },
        RecentSessionSelection::Interactive,
    )
    .unwrap()
    .unwrap();
    assert_eq!(picked.info.id.0.as_ref(), "valid");
}

#[test]
fn most_recent_cwd_propagates_non_not_found_io_errors() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "older",
        "2026-01-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    write_session(
        &root,
        cwd,
        "unreadable-newer",
        "2026-06-01T00:00:00Z",
        None,
        Some("strict"),
        false,
    );
    let view = RelocationView::load_for_sessions_root(&root).unwrap();

    let error = most_recent_local_summary_for_cwd_in_view(
        cwd,
        &view,
        |session_dir| {
            if session_dir.ends_with("unreadable-newer") {
                Err(RelocationError::Io {
                    operation: "read",
                    path: session_dir.join("summary.json"),
                    source: io::Error::new(io::ErrorKind::PermissionDenied, "injected"),
                })
            } else {
                read_summary_from_dir(session_dir)
            }
        },
        RecentSessionSelection::Interactive,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        RelocationError::Io { source, .. }
            if source.kind() == io::ErrorKind::PermissionDenied
    ));
}

#[test]
fn most_recent_cwd_prefers_last_active_at_over_updated_at() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "recent_activity",
        "2026-02-01T00:00:00Z",
        Some("2026-05-01T00:00:00Z"),
        Some("workspace"),
        false,
    );
    write_session(
        &root,
        cwd,
        "stale_activity",
        "2026-04-01T00:00:00Z",
        Some("2026-01-01T00:00:00Z"),
        Some("off"),
        false,
    );

    let picked = most_recent_local_summary_for_cwd_in_root(cwd, &root).unwrap();
    assert_eq!(picked.info.id.0.as_ref(), "recent_activity");
    assert_eq!(
        resumed_session_sandbox_profile_in_root(None, Some(cwd), &root),
        Some("workspace".to_string())
    );
}

#[test]
fn most_recent_cwd_skips_hidden_session() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "visible",
        "2026-01-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    // Newer, hidden (e.g. subagent) session: the most-recent peek must ignore it, matching what `list_sessions` resumes.
    write_session(
        &root,
        cwd,
        "hidden-newer",
        "2026-06-01T00:00:00Z",
        None,
        Some("off"),
        true,
    );

    assert_eq!(
        most_recent_local_summary_for_cwd_in_root(cwd, &root)
            .unwrap()
            .info
            .id
            .0
            .to_string(),
        "visible"
    );
    assert_eq!(
        resumed_session_sandbox_profile_in_root(None, Some(cwd), &root),
        Some("workspace".to_string())
    );
}

#[test]
fn most_recent_cwd_skips_headless_session() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    write_session(
        &root,
        cwd,
        "interactive",
        "2026-01-01T00:00:00Z",
        None,
        Some("workspace"),
        false,
    );
    let encoded = crate::util::fuigo_home::encode_cwd_dirname(cwd);
    let dir = root.join(&encoded).join("headless-newer");
    fs::create_dir_all(&dir).unwrap();
    let summary = serde_json::json!({
        "info": { "id": "headless-newer", "cwd": cwd },
        "session_summary": "",
        "created_at": "2026-06-01T00:00:00Z",
        "updated_at": "2026-06-01T00:00:00Z",
        "num_messages": 2,
        "current_model_id": "grok-3",
        "session_kind": "headless",
    });
    fs::write(dir.join("summary.json"), summary.to_string()).unwrap();

    assert_eq!(
        most_recent_local_summary_for_cwd_in_root(cwd, &root)
            .unwrap()
            .info
            .id
            .0
            .to_string(),
        "interactive"
    );
}

#[test]
fn most_recent_cwd_with_no_sessions_is_none() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    assert_eq!(
        resumed_session_sandbox_profile_in_root(None, Some("/empty/cwd"), &root),
        None
    );
}

#[test]
fn recent_summaries_are_newest_first_ties_by_id_and_agree_with_most_recent() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let cwd = "/work/proj";
    // activity time: b=05-01 (last_active), c and d tie at 04-01, a=01-01; h is hidden
    write_session(
        &root,
        cwd,
        "a",
        "2026-03-01T00:00:00Z",
        Some("2026-01-01T00:00:00Z"),
        None,
        false,
    );
    write_session(
        &root,
        cwd,
        "b",
        "2026-02-01T00:00:00Z",
        Some("2026-05-01T00:00:00Z"),
        None,
        false,
    );
    write_session(&root, cwd, "d", "2026-04-01T00:00:00Z", None, None, false);
    write_session(&root, cwd, "c", "2026-04-01T00:00:00Z", None, None, false);
    write_session(&root, cwd, "h", "2026-06-01T00:00:00Z", None, None, true);
    let view = super::storage_view(&root).unwrap();
    let ids: Vec<String> = recent_local_summaries_for_cwd_in_view(
        cwd,
        &view,
        read_summary_from_dir,
        RecentSessionSelection::Interactive,
    )
    .unwrap()
    .iter()
    .map(|s| s.info.id.0.to_string())
    .collect();
    assert_eq!(ids, ["b", "c", "d", "a"]);
    let first = most_recent_local_summary_for_cwd_in_root(cwd, &root).unwrap();
    assert_eq!(first.info.id.0.as_ref(), ids[0]);
}

/// SEC/SANDBOX-RS (R-90): mark a written session's saved profile as chosen or not, as startup stamps it.
fn stamp_explicit(root: &std::path::Path, cwd: &str, session_id: &str, explicit: bool) {
    let path = root
        .join(crate::util::fuigo_home::encode_cwd_dirname(cwd))
        .join(session_id)
        .join("summary.json");
    let mut summary: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    summary["sandbox_profile_explicit"] = serde_json::Value::Bool(explicit);
    fs::write(&path, summary.to_string()).unwrap();
}

/// R-90: resume a session the way startup does (pin the saved profile, resolve it, run the switch) and return what runs.
fn resume_under(
    root: &std::path::Path,
    session_id: &str,
    block_outside: bool,
) -> (
    crate::config::BlockOutsideSwitch,
    fuigo_sandbox::ProfileName,
) {
    let summary = super::resumed_session_summary_in_root(Some(session_id), None, root).unwrap();
    let pin = super::resume_sandbox_pin_for(
        summary.sandbox_profile.as_deref(),
        summary.sandbox_profile_explicit,
        block_outside,
    );
    let resolved = crate::agent::config::SandboxSettingsConfig::default()
        .resolve_profile(pin.as_deref(), None);
    let (switch, profile, _) = crate::config::startup_profile(
        resolved.value.parse().unwrap(),
        resolved.source == crate::agent::config::ConfigSource::Default,
        block_outside,
    );
    (switch, profile)
}

/// R-90: a session saved with the default `off` (an old session: no explicit marker) takes the switch on resume when the
/// flag is on, and keeps its pinned `off` when the flag is off.
#[test]
fn rs_default_off_session_resumed_with_flag_on_takes_the_switch() {
    use crate::config::BlockOutsideSwitch;
    use fuigo_sandbox::ProfileName;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    write_session(
        &root,
        "/work/a",
        "old-off",
        "2026-01-01T00:00:00Z",
        None,
        Some("off"),
        false,
    );
    assert_eq!(
        resume_under(&root, "old-off", true),
        (BlockOutsideSwitch::Engage, ProfileName::Workspace)
    );
    assert_eq!(
        resume_under(&root, "old-off", false),
        (BlockOutsideSwitch::Keep, ProfileName::Off)
    );
}

/// R-90: a session started with a chosen `off` saves it as chosen, and its resume keeps `off` with the warning.
#[test]
fn rs_explicit_off_is_kept_and_warned_on_resume() {
    use crate::config::BlockOutsideSwitch;
    use fuigo_sandbox::ProfileName;
    let (switch, _, (profile, explicit)) =
        crate::config::startup_profile(ProfileName::Off, false, true);
    assert_eq!(switch, BlockOutsideSwitch::KeepExplicitOff);
    assert_eq!((profile.as_str(), explicit), ("off", true));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    write_session(
        &root,
        "/work/a",
        "chosen-off",
        "2026-01-01T00:00:00Z",
        None,
        Some(&profile),
        false,
    );
    stamp_explicit(&root, "/work/a", "chosen-off", explicit);
    assert_eq!(
        resume_under(&root, "chosen-off", true),
        (BlockOutsideSwitch::KeepExplicitOff, ProfileName::Off)
    );
    assert!(crate::config::BLOCK_OUTSIDE_EXPLICIT_OFF.starts_with("warning:"));
}

/// R-90: a session started under the switch saves the pre-switch `off` as not chosen (never `workspace`), so its resume
/// runs the switch again: `Engage` is what adds the git root to the writable roots and takes the warn-not-quit path.
#[test]
fn rs_session_started_under_the_switch_resumes_into_the_switch() {
    use crate::config::BlockOutsideSwitch;
    use fuigo_sandbox::ProfileName;
    let (switch, running, (profile, explicit)) =
        crate::config::startup_profile(ProfileName::Off, true, true);
    assert_eq!(
        (switch, running),
        (BlockOutsideSwitch::Engage, ProfileName::Workspace)
    );
    assert_eq!((profile.as_str(), explicit), ("off", false));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    write_session(
        &root,
        "/work/a",
        "switched",
        "2026-01-01T00:00:00Z",
        None,
        Some(&profile),
        false,
    );
    stamp_explicit(&root, "/work/a", "switched", explicit);
    let on_disk = super::resumed_session_summary_in_root(Some("switched"), None, &root).unwrap();
    assert!(!on_disk.sandbox_profile_explicit);
    assert_eq!(
        resume_under(&root, "switched", true),
        (BlockOutsideSwitch::Engage, ProfileName::Workspace)
    );
}

/// SEC/SANDBOX-RS (R-90): an explicit `--sandbox off` at start is a choice even when it comes with a resume of a
/// default-off session, so every session this process saves is marked explicit.
#[test]
fn rs_explicit_flag_with_a_resume_is_not_default() {
    super::RESUMED_PIN_IS_DEFAULT.store(true, std::sync::atomic::Ordering::Relaxed);
    super::note_explicit_sandbox_flag();
    assert!(!super::resumed_pin_is_default());
}
