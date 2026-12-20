use super::*;

fn summary_with_kind(kind: Option<&str>) -> Summary {
    Summary {
        session_kind: kind.map(String::from),
        hidden: None,
        ..Summary::new(
            &Info {
                id: acp::SessionId::new("test"),
                cwd: "/tmp".into(),
            },
            default_model_id(),
        )
        .unwrap()
    }
}

#[test]
fn summary_round_trips_and_defaults_reasoning_effort() {
    let mut s = summary_with_kind(None);
    s.reasoning_effort = None;
    let json = serde_json::to_string(&s).unwrap();
    assert!(
        !json.contains("reasoning_effort"),
        "a None effort must not be serialized"
    );
    let back: Summary = serde_json::from_str(&json).unwrap();
    assert_eq!(back.reasoning_effort, None);

    s.reasoning_effort = Some(ReasoningEffort::Xhigh);
    let json = serde_json::to_string(&s).unwrap();
    let back: Summary = serde_json::from_str(&json).unwrap();
    assert_eq!(back.reasoning_effort, Some(ReasoningEffort::Xhigh));
}

#[test]
fn hidden_for_all_subagent_kinds() {
    for kind in ["subagent", "subagent_fork", "subagent_resume"] {
        assert!(
            summary_with_kind(Some(kind)).is_hidden(),
            "{kind} should be hidden"
        );
    }
}

#[test]
fn not_hidden_for_regular_sessions() {
    assert!(!summary_with_kind(None).is_hidden());
    assert!(!summary_with_kind(Some("fork")).is_hidden());
    assert!(!summary_with_kind(Some("worktree")).is_hidden());
}

#[test]
fn headless_is_listable_but_flagged() {
    let headless = summary_with_kind(Some("headless"));
    assert!(!headless.is_hidden(), "headless must stay listable");
    assert!(headless.is_headless());

    assert!(!summary_with_kind(None).is_headless());
    assert!(!summary_with_kind(Some("fork")).is_headless());
    assert!(!summary_with_kind(Some("subagent")).is_headless());
}

#[test]
fn explicit_hidden_overrides_session_kind() {
    let mut s = summary_with_kind(Some("subagent"));
    s.hidden = Some(false);
    assert!(!s.is_hidden(), "explicit hidden=false overrides kind");

    let mut s = summary_with_kind(None);
    s.hidden = Some(true);
    assert!(s.is_hidden(), "explicit hidden=true overrides kind");
}

#[test]
fn unused_husk_includes_worktree_stamped_empty() {
    let mut s = summary_with_kind(Some("worktree"));
    s.worktree_label = Some("fix-bug".into());
    s.num_messages = 0;
    s.session_summary.clear();
    assert!(
        s.is_unused_optimistic_husk(),
        "0-message untitled worktree stamp is still a husk"
    );
}

#[test]
fn unused_husk_excludes_fork_and_titled_or_used() {
    let mut fork = summary_with_kind(Some("fork"));
    fork.num_messages = 0;
    fork.session_summary.clear();
    assert!(!fork.is_unused_optimistic_husk());

    let mut worktree_fork = summary_with_kind(Some("worktree"));
    worktree_fork.num_messages = 0;
    worktree_fork.session_summary.clear();
    worktree_fork.worktree_label = Some("fix-bug".into());
    worktree_fork.parent_session_id = Some("parent-session".into());
    worktree_fork.forked_at = Some(chrono::Utc::now());
    assert!(
        !worktree_fork.is_unused_optimistic_husk(),
        "worktree fork provenance must stay visible"
    );

    let mut titled = summary_with_kind(Some("worktree"));
    titled.num_messages = 0;
    titled.session_summary.clear();
    titled.generated_title = Some("named".into());
    assert!(!titled.is_unused_optimistic_husk());

    let mut used = summary_with_kind(None);
    used.session_summary.clear();
    used.num_messages = 1;
    assert!(!used.is_unused_optimistic_husk());
}

/// F3-SNAP-12 (P-30, R-87): a session where only a screen was opened (untitled, 0 messages, no fork provenance) is not
/// offered by the `/resume` picker (`fuigo/session/list` -> `build_unified_list`), with or without the relax widen.
/// `merge` itself keeps it, because the relax gate counts it.
#[tokio::test]
#[serial_test::serial]
async fn resume_list_skips_screen_only_session() {
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use crate::session::unified_list::{ListReq, build_unified_list};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", tmp.path());
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let husk = Info {
        id: acp::SessionId::new("screen-only"),
        cwd: "/work".into(),
    };
    let named = Info {
        id: acp::SessionId::new("named"),
        cwd: "/work".into(),
    };
    for info in [&husk, &named] {
        adapter
            .init_session(info, default_model_id())
            .await
            .unwrap();
    }
    adapter
        .update_session_title(&named, "named".into())
        .await
        .unwrap();
    // A used session, so `merge`'s one-empty-session-per-cwd dedup cannot hide the husk on its own.
    let named_summary = adapter.session_dir(&named).join("summary.json");
    let mut raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&named_summary).unwrap()).unwrap();
    raw["num_messages"] = serde_json::json!(2);
    #[allow(
        clippy::disallowed_methods,
        reason = "test fixture: edits a summary in a test-owned FUIGO_HOME; no session writer runs there"
    )]
    std::fs::write(&named_summary, serde_json::to_vec(&raw).unwrap()).unwrap();
    let local = adapter.list_sessions(None).await.unwrap();
    assert_eq!(local.len(), 2);
    assert_eq!(
        crate::session::merge::merge(vec![], local, None, &[], 20).len(),
        2,
        "merge keeps the husk"
    );
    for cwd_scope in [
        crate::session::merge::CwdScope::WithSiblings,
        crate::session::merge::CwdScope::RelaxIfEmpty,
    ] {
        let listed = build_unified_list(
            None,
            None,
            ListReq {
                cwd: Some("/work".into()),
                cwd_scope,
                ..Default::default()
            },
        )
        .await;
        let ids: Vec<_> = listed
            .rows
            .iter()
            .map(|r| r.legacy.session_id.as_str())
            .collect();
        assert_eq!(ids, ["named"], "{cwd_scope:?}: screen-only session listed");
    }
}

/// Two sessions that only have saved side answers, in one folder, both show in `/resume` (the list `merge` builds).
#[tokio::test]
#[serial_test::serial]
async fn resume_list_keeps_both_side_only_sessions_in_one_folder() {
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use crate::session::unified_list::{ListReq, build_unified_list};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let _env = fuigo_test_support::EnvGuard::set("FUIGO_HOME", tmp.path());
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    for (id, question) in [
        ("side-one", "what is the status?"),
        ("side-two", "why is it slow?"),
    ] {
        let info = Info {
            id: acp::SessionId::new(id),
            cwd: "/work".into(),
        };
        adapter
            .init_session(&info, default_model_id())
            .await
            .unwrap();
        let entry: BtwEntry = serde_json::from_value(serde_json::json!({
            "btwSessionId": "btw-1",
            "parentSessionId": id,
            "askedAt": "2026-01-01T12:00:00Z",
            "question": question,
            "answer": "fine",
            "model": "test-model",
            "success": true,
        }))
        .unwrap();
        adapter.append_btw(&info, &entry).await.unwrap();
    }
    for cwd_scope in [
        crate::session::merge::CwdScope::WithSiblings,
        crate::session::merge::CwdScope::RelaxIfEmpty,
    ] {
        let listed = build_unified_list(
            None,
            None,
            ListReq {
                cwd: Some("/work".into()),
                cwd_scope,
                ..Default::default()
            },
        )
        .await;
        let mut ids: Vec<_> = listed
            .rows
            .iter()
            .map(|r| r.legacy.session_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["side-one", "side-two"], "{cwd_scope:?}");
    }
}
