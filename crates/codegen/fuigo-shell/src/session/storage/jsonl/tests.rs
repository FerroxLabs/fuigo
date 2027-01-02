#![cfg_attr(rustfmt, rustfmt::skip)]
use super::*;
use crate::session::info::Info;
use crate::session::persistence::default_model_id;
use crate::session::storage::{CopySessionOptions, SessionUpdate};
use crate::tools::todo::TodoState;
use agent_client_protocol as acp;
use tempfile::TempDir;
/// One session id per test: the process has one writer per id, so tests that share an id wait for each other.
fn create_test_info() -> Info {
    let thread = std::thread::current();
    let test = thread.name().and_then(|name| name.rsplit("::").next()).unwrap_or("main");
    Info {
        id: acp::SessionId::new(format!("test-session-{test}")),
        cwd: "/test/workspace".to_string(),
    }
}
fn create_test_chat_messages() -> Vec<ConversationItem> {
    vec![
            ConversationItem::user("Hello world"),
            ConversationItem::user("How are you?"),
            ConversationItem::user("Test message"),
        ]
}
fn create_test_notification() -> acp::SessionNotification {
    acp::SessionNotification::new(
        acp::SessionId::new("test-session-123"),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("Test response".to_string()),
                ),
            ),
        ),
    )
}
fn create_test_plan_state() -> TodoState {
    TodoState::default()
}
#[tokio::test]
async fn r376_btw_history_skips_oversized_and_unterminated_records() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let path = adapter.btw_history_file(&info);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = |answer: &str| serde_json::json!({
        "btwSessionId": answer,
        "parentSessionId": info.id,
        "askedAt": "2026-01-01T12:00:00Z",
        "question": "question",
        "answer": answer,
        "model": "test-model",
        "success": true,
    });
    let mut file = std::fs::File::create(path).unwrap();
    write!(file, "{}", row("oversized")).unwrap();
    let padding = [b' '; 64 * 1024];
    for _ in 0..1024 {
        file.write_all(&padding).unwrap();
    }
    write!(file, "\n{}\n{}", row("complete"), row("unterminated")).unwrap();
    drop(file);

    let entries = adapter.read_btw_history(&info, 5).await.unwrap();
    assert_eq!(entries.iter().map(|entry| entry.answer.as_str()).collect::<Vec<_>>(), ["complete"]);
}
#[tokio::test]
async fn r404_btw_history_keeps_the_newest_questions_across_reply_order() {
    let dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(dir.path().to_path_buf());
    let info = create_test_info();
    let path = adapter.btw_history_file(&info);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(path).unwrap();
    for day in [6, 3, 5, 2, 4, 1] {
        let row = serde_json::json!({
            "btwSessionId": format!("btw-{day}"),
            "parentSessionId": info.id,
            "askedAt": format!("2026-01-{day:02}T12:00:00Z"),
            "question": format!("question {day}"),
            "answer": "answer",
            "model": "test-model",
            "success": true,
        });
        writeln!(file, "{row}").unwrap();
    }
    let entries = adapter.read_btw_history(&info, 5).await.unwrap();
    let questions: Vec<_> = entries.iter().map(|entry| entry.question.as_str()).collect();
    assert_eq!(questions, ["question 2", "question 3", "question 4", "question 5", "question 6"]);
}
#[tokio::test]
async fn write_compaction_segment_numbers_and_indexes_resume_safely() {
    use crate::extensions::notification::CompactionSegmentFile;
    use fuigo_sampling_types::ConversationItem;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let seg = |summary: &str| CompactionSegmentFile {
        items: vec![ConversationItem::user("a"), ConversationItem::user("b")],
        summary: summary.to_string(),
        detail: fuigo_chat_state::CompactionDetail::Verbose,
        checkpoint: None,
        timestamp: "2026-01-01T00:00:00Z".to_string(),
    };
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.write_compaction_segment(&info, &seg("first")).await.unwrap();
    adapter.write_compaction_segment(&info, &seg("second")).await.unwrap();
    let base = adapter
        .session_dir(&info)
        .join(fuigo_compaction_transcript::COMPACTION_DIR);
    let read = |p: &str| std::fs::read_to_string(base.join(p)).unwrap();
    assert!(read("segment_000.md").contains("# HISTORICAL -- DO NOT EDIT"));
    assert!(read("segment_001.md").contains("second"));
    let index = read("INDEX.md");
    assert_eq!(
            index.matches("# Compaction Segment Index").count(),
            1,
            "title + header written exactly once"
        );
    assert!(index.contains("| 000 | segment_000.md | 2 |"));
    assert!(index.contains("| 001 | segment_001.md | 2 |"));
    let resumed = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    resumed.write_compaction_segment(&info, &seg("third")).await.unwrap();
    assert!(read("segment_000.md").contains("first"));
    assert!(base.join("segment_002.md").exists());
    let index = read("INDEX.md");
    assert_eq!(index.matches("# Compaction Segment Index").count(), 1);
    assert_eq!(index.lines().filter(|l| l.contains("segment_")).count(), 3);
}
#[tokio::test]
async fn update_current_model_persists_leaves_and_clears_reasoning_effort() {
    use fuigo_sampling_types::ReasoningEffort;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let model = default_model_id();
    adapter.init_session(&info, model.clone()).await.unwrap();
    adapter
        .update_current_model_and_agent(
            &info,
            Some(&model),
            None,
            Some(Some(ReasoningEffort::High)),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
            adapter.read_summary_sync(&info).unwrap().reasoning_effort,
            Some(ReasoningEffort::High),
        );
    adapter.update_current_model(&info, &model).await.unwrap();
    assert_eq!(
            adapter.read_summary_sync(&info).unwrap().reasoning_effort,
            Some(ReasoningEffort::High),
            "model-only update must not wipe the persisted effort",
        );
    adapter
        .update_current_model_and_agent(&info, Some(&model), None, Some(None), None)
        .await
        .unwrap();
    assert_eq!(
            adapter.read_summary_sync(&info).unwrap().reasoning_effort,
            None,
        );
}
#[tokio::test]
async fn test_jsonl_round_trip() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let summary = adapter.init_session(&info, default_model_id()).await.unwrap();
    assert_eq!(summary.info.id, info.id);
    assert_eq!(summary.current_model_id, default_model_id());
    let messages = create_test_chat_messages();
    for msg in &messages {
        adapter.append_chat_message(&info, msg).await.unwrap();
    }
    let notification = create_test_notification();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(notification)))
        .await
        .unwrap();
    let plan_state = create_test_plan_state();
    adapter.write_plan_state(&info, &plan_state).await.unwrap();
    let new_model = acp::ModelId::new("grok-4.3");
    adapter.update_current_model(&info, &new_model).await.unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.summary.info.id, info.id);
    assert_eq!(loaded.summary.current_model_id, new_model);
    assert_eq!(loaded.chat_history.len(), messages.len());
    assert_eq!(loaded.updates.len(), 1);
    assert!(loaded.plan_state.is_some());
}
/// Resume from updates.jsonl alone: when chat_history.jsonl is missing, load rebuilds it from the ACP update stream.
/// The update stream is the durable source of truth.
#[tokio::test]
async fn load_rebuilds_chat_history_from_updates() {
    use agent_client_protocol::{
        ContentBlock, ContentChunk, SessionUpdate as Acp, TextContent,
    };
    let temp_dir = TempDir::new().unwrap();
    // Its own id: the shared test id's writer slot is per id, so a parallel test holding it would turn this load's
    // repair into a read-only one.
    let info = Info { id: acp::SessionId::new("load-rebuilds-chat-history"), ..create_test_info() };
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let text = |s: &str| ContentChunk::new(
        ContentBlock::Text(TextContent::new(s.to_string())),
    );
    let notify = |u| SessionUpdate::Acp(
        Box::new(acp::SessionNotification::new(info.id.clone(), u)),
    );
    adapter
        .append_update(&info, &notify(Acp::UserMessageChunk(text("ping"))))
        .await
        .unwrap();
    adapter
        .append_update(&info, &notify(Acp::AgentMessageChunk(text("pong"))))
        .await
        .unwrap();
    let chat_path = adapter.session_dir(&info).join("chat_history.jsonl");
    assert_eq!(std::fs::metadata(&chat_path).map(|m| m.len()).unwrap_or(0), 0);
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.chat_history.len(), 2, "one user + one agent conversation item");
    assert!(matches!(loaded.chat_history[0], ConversationItem::User(_)));
    assert!(matches!(loaded.chat_history[1], ConversationItem::Assistant(_)));
    let persisted = std::fs::read_to_string(&chat_path).unwrap();
    assert!(
            persisted.contains("ping") && persisted.contains("pong"),
            "rebuilt cache carries the transcript text"
        );
}
#[tokio::test]
async fn workflow_run_manifest_round_trips_and_clear_tombstone_wins() {
    use crate::session::workflow::store::{
        script_revision_path, WorkflowRunManifest, WORKFLOW_RUN_MANIFEST_VERSION,
    };
    use crate::session::workflow::tracker::WorkflowTracker;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let mut tracker = WorkflowTracker::default();
    let state = tracker
        .start_run(
            "wf_restore".into(),
            "demo".into(),
            "ship".into(),
            Vec::new(),
            None,
            Some("workflows/wf_restore/journal.jsonl".into()),
        );
    let run_dir = adapter.session_dir(&info).join("workflows/wf_restore");
    std::fs::create_dir_all(run_dir.join("scripts")).unwrap();
    std::fs::write(script_revision_path(&run_dir, 0), "complete(\"ok\");").unwrap();
    std::fs::write(run_dir.join("args.json"), r#"{"objective":"ship"}"#).unwrap();
    let manifest = WorkflowRunManifest {
        version: WORKFLOW_RUN_MANIFEST_VERSION,
        state,
        script_revision: 0,
    };
    adapter.write_workflow_run_state(&info, &manifest).await.unwrap();
    let loaded = adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.workflow_runs.len(), 1);
    assert_eq!(loaded.workflow_runs[0].script, "complete(\"ok\");");
    assert_eq!(loaded.workflow_runs[0].args, serde_json::json!({"objective": "ship"}));
    assert_eq!(loaded.workflow_runs[0].effort, None);
    let effort_path = run_dir.join("effort");
    std::fs::write(&effort_path, "high").unwrap();
    let loaded_with_effort = adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded_with_effort.workflow_runs[0].effort,
            Some(fuigo_sampling_types::ReasoningEffort::High));
    for invalid in ["XHIGH", "turbo"] {
        std::fs::write(&effort_path, invalid).unwrap();
        assert!(
                adapter
                    .load_session_without_updates(&info, crate::session::storage::Access::Reader)
                    .await
                    .unwrap()
                    .workflow_runs
                    .is_empty(),
                "present effort sidecar must be canonical: {invalid}"
            );
    }
    std::fs::remove_file(&effort_path).unwrap();
    std::fs::create_dir(&effort_path).unwrap();
    assert!(adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap().workflow_runs.is_empty());
    std::fs::remove_dir(&effort_path).unwrap();
    std::fs::write(&effort_path, [0xff]).unwrap();
    assert!(adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap().workflow_runs.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let effort_target = run_dir.join("effort-target");
        std::fs::write(&effort_target, "high").unwrap();
        std::fs::remove_file(&effort_path).unwrap();
        symlink(&effort_target, &effort_path).unwrap();
        assert!(adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap().workflow_runs.is_empty());
        std::fs::remove_file(&effort_path).unwrap();
        std::fs::remove_file(&effort_target).unwrap();
    }
    std::fs::write(&effort_path, "high").unwrap();
    let mut legacy = manifest.clone();
    legacy.version = 2;
    adapter.write_workflow_run_state(&info, &legacy).await.unwrap();
    let loaded_v2 = adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded_v2.workflow_runs.len(), 1);
    assert_eq!(loaded_v2.workflow_runs[0].manifest.version, 2);
    adapter.delete_workflow_run_state(&info, "wf_restore").await.unwrap();
    // F1 §3.2: a cleared run is never written, and an acknowledged write reports that instead of success.
    assert_eq!(
        adapter.write_workflow_run_state(&info, &manifest).await.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(run_dir.join("cleared").is_file());
    assert!(
            adapter
                .load_session_without_updates(&info, crate::session::storage::Access::Reader)
                .await
                .unwrap()
                .workflow_runs
                .is_empty()
        );
}
#[cfg(unix)]
#[tokio::test]
async fn workflow_restore_rejects_symlinks_and_caps_run_count() {
    use std::os::unix::fs::symlink;
    use crate::session::workflow::store::{
        MAX_RESTORED_WORKFLOW_RUNS, WORKFLOW_RUN_MANIFEST_VERSION, WorkflowRunManifest,
        script_revision_path,
    };
    use crate::session::workflow::tracker::WorkflowTracker;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let workflows = adapter.session_dir(&info).join("workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    for index in 0..=MAX_RESTORED_WORKFLOW_RUNS {
        let run_id = format!("wf_{index:03}");
        let run_dir = workflows.join(&run_id);
        std::fs::create_dir_all(run_dir.join("scripts")).unwrap();
        let mut tracker = WorkflowTracker::default();
        let state = tracker
            .start_run(
                run_id.clone(),
                "demo".into(),
                "ship".into(),
                Vec::new(),
                None,
                Some(format!("workflows/{run_id}/journal.jsonl")),
            );
        let manifest = WorkflowRunManifest {
            version: WORKFLOW_RUN_MANIFEST_VERSION,
            state,
            script_revision: 0,
        };
        std::fs::write(
                run_dir.join("state.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        std::fs::write(script_revision_path(&run_dir, 0), "complete(\"ok\");").unwrap();
        std::fs::write(run_dir.join("args.json"), "{}").unwrap();
    }
    let attacker = temp_dir.path().join("attacker.json");
    std::fs::write(&attacker, "{}").unwrap();
    let symlinked = workflows.join("wf_symlink");
    std::fs::create_dir_all(symlinked.join("scripts")).unwrap();
    symlink(&attacker, symlinked.join("state.json")).unwrap();
    let loaded = adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.workflow_runs.len(), MAX_RESTORED_WORKFLOW_RUNS - 1);
    assert!(
            loaded
                .workflow_runs
                .iter()
                .all(|run| run.manifest.state.run_id != "wf_symlink")
        );
}
#[tokio::test]
async fn workflow_restore_cap_ignores_cleared_runs_and_files() {
    use crate::session::workflow::store::{
        MAX_RESTORED_WORKFLOW_RUNS, WORKFLOW_RUN_MANIFEST_VERSION, WorkflowRunManifest,
        script_revision_path,
    };
    use crate::session::workflow::tracker::WorkflowTracker;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let workflows = adapter.session_dir(&info).join("workflows");
    for index in 0..=MAX_RESTORED_WORKFLOW_RUNS {
        let cleared = workflows.join(format!("wf_{index:03}"));
        std::fs::create_dir_all(&cleared).unwrap();
        std::fs::write(cleared.join("cleared"), "").unwrap();
    }
    let run_id = "wf_live".to_string();
    let run_dir = workflows.join(&run_id);
    std::fs::create_dir_all(run_dir.join("scripts")).unwrap();
    let state = WorkflowTracker::default().start_run(
        run_id.clone(),
        "demo".into(),
        "ship".into(),
        Vec::new(),
        None,
        Some(format!("workflows/{run_id}/journal.jsonl")),
    );
    let manifest = WorkflowRunManifest {
        version: WORKFLOW_RUN_MANIFEST_VERSION,
        state,
        script_revision: 0,
    };
    std::fs::write(run_dir.join("state.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
    std::fs::write(script_revision_path(&run_dir, 0), "complete(\"ok\");").unwrap();
    std::fs::write(run_dir.join("args.json"), "{}").unwrap();

    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap();
    assert_eq!(loaded.workflow_runs.len(), 1);
    assert_eq!(loaded.workflow_runs[0].manifest.state.run_id, "wf_live");

    for index in 0..=MAX_RESTORED_WORKFLOW_RUNS {
        std::fs::write(workflows.join(format!("zz_file_{index:03}")), "").unwrap();
    }
    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap();
    assert_eq!(loaded.workflow_runs.len(), 1);
}
/// `load_session_without_updates` always defers rewind points while the full `load_session` / `load_rewind_points` still return them.
#[tokio::test]
async fn load_session_without_updates_defers_rewind_points() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(0)).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(1)).await.unwrap();
    adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    let full = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(full.rewind_points.len(), 2);
    assert_eq!(adapter.load_rewind_points(&info).await.unwrap().len(), 2);
    let path = adapter.rewind_points_file_path(&info).unwrap();
    assert!(path.ends_with("rewind_points.jsonl"));
}
/// The disk-authoritative ConversationOnly merge persists the correct merged/truncated set.
#[tokio::test]
async fn merge_rewind_points_from_persists_merged_set() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    adapter.merge_rewind_points_from(&info, 1).await.unwrap();
    let after = adapter.load_rewind_points(&info).await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].prompt_index, 0);
}
/// A malformed on-disk line is never dropped by the merge. Before P114 the merge aborted on it (and so did every later
/// merge and truncation, for good); now it succeeds and keeps the line byte for byte, since it records which prompt's
/// saved files are missing (Fable P111 #1).
#[tokio::test]
async fn merge_rewind_points_from_keeps_a_malformed_line() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let original = "garbage{not json\n";
    tokio::fs::write(&path, original).await.unwrap();
    adapter.merge_rewind_points_from(&info, 1).await.expect("a malformed line does not block the merge");
    assert_eq!(
            tokio::fs::read_to_string(&path).await.unwrap(),
            original,
            "the malformed line is kept byte for byte"
        );
}
/// File-content `file_snapshots` must round-trip through the on-disk read-modify-write merge (not just index/count).
#[tokio::test]
async fn merge_rewind_points_from_round_trips_file_snapshots() {
    use fuigo_paths::RelPathBuf;
    use fuigo_workspace::session::file_state::{FileSnapshot, RewindPoint};
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let mut p0 = RewindPoint::new(0);
    p0.add_snapshot(
        FileSnapshot::new(RelPathBuf::new("a.rs").unwrap(), Some("a-v0".into())),
    );
    let mut p1 = RewindPoint::new(1);
    p1.add_snapshot(
        FileSnapshot::new(RelPathBuf::new("b.rs").unwrap(), Some("b-v1".into())),
    );
    adapter.append_rewind_point(&info, &p0).await.unwrap();
    adapter.append_rewind_point(&info, &p1).await.unwrap();
    adapter.merge_rewind_points_from(&info, 1).await.unwrap();
    let after = adapter.load_rewind_points(&info).await.unwrap();
    assert_eq!(after.len(), 1);
    let m0 = &after[0];
    assert_eq!(m0.prompt_index, 0);
    assert_eq!(
            m0.get_snapshot_by_rel(&RelPathBuf::new("a.rs").unwrap())
                .unwrap()
                .content,
            Some("a-v0".into())
        );
    assert_eq!(
            m0.get_snapshot_by_rel(&RelPathBuf::new("b.rs").unwrap())
                .unwrap()
                .content,
            Some("b-v1".into())
        );
}
/// A `write_jsonl`-backed rewrite (here `truncate_rewind_points_from`) renames the target into place and leaves NO `*.jsonl.tmp` behind.
#[tokio::test]
async fn write_jsonl_leaves_no_temp_and_renames_target() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    adapter.truncate_rewind_points_from(&info, 2).await.unwrap();
    let kept = adapter.load_rewind_points(&info).await.unwrap();
    assert_eq!(
            kept.iter().map(|p| p.prompt_index).collect::<Vec<_>>(),
            vec![0, 1]
        );
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let leftover_tmps: Vec<String> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
            leftover_tmps.is_empty(),
            "no *.tmp should remain after write_jsonl: {leftover_tmps:?}"
        );
}
/// The resume/read paths must not mutate the on-disk `updates.jsonl` or `rewind_points.jsonl`, and ACU lines stay on disk.
#[tokio::test]
async fn reads_never_modify_rewind_or_updates_files() {
    use fuigo_workspace::session::file_state::{FileStateTracker, RewindPoint};
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(0)).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(1)).await.unwrap();
    let updates_path = adapter.updates_file_path(&info).unwrap();
    let acu = r#"{"timestamp":0,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"available_commands_update","availableCommands":[]}}}"#;
    tokio::fs::write(&updates_path, format!("{acu}\n")).await.unwrap();
    let rewind_path = adapter.rewind_points_file_path(&info).unwrap();
    let rewind_before = std::fs::read(&rewind_path).unwrap();
    let updates_before = std::fs::read(&updates_path).unwrap();
    adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    let tracker = FileStateTracker::with_lazy_source(rewind_path.clone());
    assert_eq!(tracker.get_rewind_points().await.len(), 2);
    assert_eq!(
            std::fs::read(&rewind_path).unwrap(),
            rewind_before,
            "rewind_points.jsonl must be unchanged by reads"
        );
    assert_eq!(
            std::fs::read(&updates_path).unwrap(),
            updates_before,
            "updates.jsonl must be unchanged by reads"
        );
    let updates_str = String::from_utf8(updates_before).unwrap();
    assert!(
            updates_str.contains("available_commands_update"),
            "ACU stays persisted on disk (only skipped on forward)"
        );
}
#[tokio::test]
async fn delete_session_removes_dir_and_is_idempotent() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let dir = adapter.session_dir(&info);
    assert!(dir.exists(), "session dir should exist after init");
    adapter.delete_session(&info).await.unwrap();
    assert!(!dir.exists(), "session dir should be gone after delete");
    assert!(
            adapter.load_summary(&info).await.is_err(),
            "summary must not load after delete"
        );
    adapter.delete_session(&info).await.expect("second delete must succeed");
}
#[tokio::test]
async fn test_fuigo_session_update_round_trip() {
    use crate::extensions::notification::{
        DiffContent, SessionNotification as FuigoSessionNotification,
        SessionUpdate as FuigoSessionUpdateType,
    };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let fuigo_notification = FuigoSessionNotification {
        session_id: acp::SessionId::new("test-session-123"),
        update: FuigoSessionUpdateType::DiffReview {
            content: vec![DiffContent {
                    diff: acp::Diff::new(
                        std::path::PathBuf::from("/test/file.rs"),
                        "new code".to_string(),
                    )
                    .old_text(Some("old code".to_string())),
                }],
        },
        meta: None,
    };
    adapter
        .append_update(&info, &SessionUpdate::Fuigo(Box::new(fuigo_notification.clone())))
        .await
        .unwrap();
    let acp_notification = create_test_notification();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(acp_notification)))
        .await
        .unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(
            loaded.updates.len(),
            2,
            "Should have 2 updates (1 Ferrox Labs + 1 ACP)"
        );
    match &loaded.updates[0] {
        SessionUpdate::Fuigo(notification) => {
            assert_eq!(notification.session_id.0.as_ref(), "test-session-123");
            match &notification.update {
                FuigoSessionUpdateType::DiffReview { content } => {
                    assert_eq!(content.len(), 1);
                    assert_eq!(
                            content[0].diff.path,
                            std::path::PathBuf::from("/test/file.rs")
                        );
                }
                _ => {
                    panic!("Expected DiffReview, got different update type");
                }
            }
        }
        _ => panic!("Expected Ferrox Labs update as first item"),
    }
    match &loaded.updates[1] {
        SessionUpdate::Acp(_) => {}
        _ => panic!("Expected ACP update as second item"),
    }
}
/// SubagentSpawned and SubagentFinished must survive JSONL round-trip with exact field preservation.
#[tokio::test]
async fn test_subagent_notifications_round_trip() {
    use crate::extensions::notification::{
        SessionNotification as FuigoSessionNotification,
        SessionUpdate as FuigoSessionUpdateType,
    };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let spawned = FuigoSessionNotification {
        session_id: acp::SessionId::new("parent-session"),
        update: FuigoSessionUpdateType::SubagentSpawned {
            background: false,
            worktree_path: None,
            subagent_id: "child-001".to_string(),
            parent_session_id: "parent-session".to_string(),
            spawned_by: None,
            parent_prompt_id: Some("turn-123".to_string()),
            child_session_id: "child-001".to_string(),
            subagent_type: "general-purpose".to_string(),
            description: "Read README.md".to_string(),
            effective_context_source: None,
            context_normalized: false,
            capability_mode: None,
            persona: None,
            role: None,
            model: None,
            resumed_from: None,
            workflow_run_id: None,
            tool_call_id: None,
        },
        meta: None,
    };
    adapter.append_update(&info, &SessionUpdate::Fuigo(Box::new(spawned))).await.unwrap();
    let finished = FuigoSessionNotification {
        session_id: acp::SessionId::new("parent-session"),
        update: FuigoSessionUpdateType::SubagentFinished {
            subagent_id: "child-001".to_string(),
            child_session_id: "child-001".to_string(),
            status: "completed".to_string(),
            error: None,
            tool_calls: 5,
            turns: 2,
            duration_ms: 12345,
            tokens_used: 0,
            output: None,
            will_wake: false,
        },
        meta: None,
    };
    adapter.append_update(&info, &SessionUpdate::Fuigo(Box::new(finished))).await.unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.updates.len(), 2);
    match &loaded.updates[0] {
        SessionUpdate::Fuigo(notification) => {
            match &notification.update {
                FuigoSessionUpdateType::SubagentSpawned {
                    subagent_id,
                    child_session_id,
                    description,
                    subagent_type,
                    ..
                } => {
                    assert_eq!(subagent_id, "child-001");
                    assert_eq!(child_session_id, "child-001");
                    assert_eq!(description, "Read README.md");
                    assert_eq!(subagent_type, "general-purpose");
                }
                other => panic!("Expected SubagentSpawned, got {other:?}"),
            }
        }
        other => panic!("Expected Fuigo update, got {other:?}"),
    }
    match &loaded.updates[1] {
        SessionUpdate::Fuigo(notification) => {
            match &notification.update {
                FuigoSessionUpdateType::SubagentFinished {
                    subagent_id,
                    status,
                    tool_calls,
                    turns,
                    duration_ms,
                    error,
                    ..
                } => {
                    assert_eq!(subagent_id, "child-001");
                    assert_eq!(status, "completed");
                    assert_eq!(*tool_calls, 5);
                    assert_eq!(*turns, 2);
                    assert_eq!(*duration_ms, 12345);
                    assert!(error.is_none());
                }
                other => panic!("Expected SubagentFinished, got {other:?}"),
            }
        }
        other => panic!("Expected Fuigo update, got {other:?}"),
    }
    let raw_jsonl = tokio::fs::read_to_string(
            adapter.session_dir(&info).join("updates.jsonl"),
        )
        .await
        .unwrap();
    let lines: Vec<&str> = raw_jsonl.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
            lines.len(),
            2,
            "Expected 2 JSONL lines (spawned + finished), got {}",
            lines.len()
        );
    let spawned_json: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(spawned_json["method"], "_fuigo/session/update");
    let spawned_update = &spawned_json["params"]["update"];
    assert_eq!(spawned_update["sessionUpdate"], "subagent_spawned");
    assert_eq!(spawned_update["subagent_id"], "child-001");
    let finished_json: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(finished_json["method"], "_fuigo/session/update");
    let finished_update = &finished_json["params"]["update"];
    assert_eq!(finished_update["sessionUpdate"], "subagent_finished");
    assert_eq!(finished_update["tool_calls"], 5);
    assert_eq!(finished_update["duration_ms"], 12345);
}
#[tokio::test]
async fn test_subagent_spawned_resumed_roundtrip() {
    use crate::extensions::notification::{
        SessionNotification as FuigoSessionNotification,
        SessionUpdate as FuigoSessionUpdateType,
    };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let spawned = FuigoSessionNotification {
        session_id: acp::SessionId::new("resume-parent"),
        update: FuigoSessionUpdateType::SubagentSpawned {
            background: false,
            worktree_path: None,
            subagent_id: "child-resumed".to_string(),
            parent_session_id: "resume-parent".to_string(),
            spawned_by: None,
            parent_prompt_id: Some("turn-5".to_string()),
            child_session_id: "child-resumed".to_string(),
            subagent_type: "general-purpose".to_string(),
            description: "fix review feedback".to_string(),
            effective_context_source: Some("resumed".to_string()),
            context_normalized: false,
            capability_mode: None,
            persona: Some("implementer".to_string()),
            role: None,
            model: None,
            resumed_from: Some("source-agent-id".to_string()),
            workflow_run_id: None,
            tool_call_id: None,
        },
        meta: None,
    };
    adapter.append_update(&info, &SessionUpdate::Fuigo(Box::new(spawned))).await.unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.updates.len(), 1);
    match &loaded.updates[0] {
        SessionUpdate::Fuigo(notification) => {
            match &notification.update {
                FuigoSessionUpdateType::SubagentSpawned {
                    subagent_id,
                    effective_context_source,
                    persona,
                    resumed_from,
                    ..
                } => {
                    assert_eq!(subagent_id, "child-resumed");
                    assert_eq!(effective_context_source.as_deref(), Some("resumed"),);
                    assert_eq!(persona.as_deref(), Some("implementer"));
                    assert_eq!(
                        resumed_from.as_deref(),
                        Some("source-agent-id"),
                        "resumed_from should round-trip through JSONL persistence"
                    );
                }
                other => panic!("Expected SubagentSpawned, got {other:?}"),
            }
        }
        other => panic!("Expected Fuigo update, got {other:?}"),
    }
}
#[tokio::test]
async fn test_load_prompts_only() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let user_prompt1 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("First user prompt".to_string()),
                ),
            ),
        ),
    );
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(user_prompt1)))
        .await
        .unwrap();
    let agent_msg = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("Agent response".to_string()),
                ),
            ),
        ),
    );
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(agent_msg)))
        .await
        .unwrap();
    let user_prompt2 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("Second user prompt".to_string()),
                ),
            ),
        ),
    );
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(user_prompt2)))
        .await
        .unwrap();
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0], "First user prompt");
    assert_eq!(prompts[1], "Second user prompt");
}
#[tokio::test]
async fn test_load_prompts_only_empty_session() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert!(prompts.is_empty());
}
#[tokio::test]
async fn test_load_prompts_only_nonexistent_session() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("nonexistent"),
        cwd: "/nonexistent".to_string(),
    };
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert!(prompts.is_empty());
}
/// A user prompt streamed as two consecutive `UserMessageChunk` updates must be merged into a single prompt string, not split into two.
#[tokio::test]
async fn test_load_prompts_only_merges_multi_chunk_prompt() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("multi-chunk-test"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chunk1 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("Hello ".to_string())),
            ),
        ),
    );
    let chunk2 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("world".to_string())),
            ),
        ),
    );
    let agent_reply = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("Hi!".to_string())),
            ),
        ),
    );
    adapter.append_update(&info, &SessionUpdate::Acp(Box::new(chunk1))).await.unwrap();
    adapter.append_update(&info, &SessionUpdate::Acp(Box::new(chunk2))).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(agent_reply)))
        .await
        .unwrap();
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert_eq!(
            prompts.len(),
            1,
            "expected 1 merged prompt, got: {prompts:?}"
        );
    assert_eq!(prompts[0], "Hello world");
}
/// `RewindMarker` updates must truncate dead-branch prompts so only the current timeline's prompts are returned.
#[tokio::test]
async fn test_load_prompts_only_applies_rewind_truncation() {
    use crate::extensions::notification::{
        SessionNotification as FuigoNotification, SessionUpdate as FuigoSessionUpdate,
    };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("rewind-test"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let user1 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("first prompt".to_string()),
                ),
            ),
        ),
    );
    let agent1 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("answer1".to_string())),
            ),
        ),
    );
    let user2 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("dead branch".to_string())),
            ),
        ),
    );
    let agent2 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("answer2".to_string())),
            ),
        ),
    );
    let rewind = FuigoNotification {
        session_id: info.id.clone(),
        update: FuigoSessionUpdate::RewindMarker {
            target_prompt_index: 1,
            created_at: "2024-01-01T00:00:00Z".to_string(),
        },
        meta: None,
    };
    let user3 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("new second prompt".to_string()),
                ),
            ),
        ),
    );
    let agent3 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("answer3".to_string())),
            ),
        ),
    );
    for update in [
        SessionUpdate::Acp(Box::new(user1)),
        SessionUpdate::Acp(Box::new(agent1)),
        SessionUpdate::Acp(Box::new(user2)),
        SessionUpdate::Acp(Box::new(agent2)),
        SessionUpdate::Fuigo(Box::new(rewind)),
        SessionUpdate::Acp(Box::new(user3)),
        SessionUpdate::Acp(Box::new(agent3)),
    ] {
        adapter.append_update(&info, &update).await.unwrap();
    }
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert_eq!(
            prompts,
            vec!["first prompt", "new second prompt"],
            "dead-branch prompt should have been removed by rewind"
        );
}
/// Malformed JSON lines between valid chunks must not break the extraction of surrounding prompts.
#[tokio::test]
async fn test_load_prompts_only_robust_to_malformed_lines() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("malformed-test"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let user1 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("valid prompt".to_string()),
                ),
            ),
        ),
    );
    let agent_end = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(acp::TextContent::new("ok".to_string())),
            ),
        ),
    );
    adapter.append_update(&info, &SessionUpdate::Acp(Box::new(user1))).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(agent_end)))
        .await
        .unwrap();
    let updates_path = adapter.updates_file_path(&info).unwrap();
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&updates_path)
            .unwrap();
        writeln!(f, "not valid json {{{{{{").unwrap();
    }
    let user2 = acp::SessionNotification::new(
        info.id.clone(),
        acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(
                acp::ContentBlock::Text(
                    acp::TextContent::new("second valid prompt".to_string()),
                ),
            ),
        ),
    );
    adapter.append_update(&info, &SessionUpdate::Acp(Box::new(user2))).await.unwrap();
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert_eq!(
            prompts,
            vec!["valid prompt", "second valid prompt"],
            "malformed line should not drop surrounding valid prompts"
        );
}
/// A large synthetic session with interleaved tool calls extracts correctly.
/// The selective parser never allocates full notifications for the non-user updates that dominate a real file.
#[tokio::test]
async fn test_load_prompts_only_large_session() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("large-session-test"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    const TURNS: usize = 200;
    for i in 0..TURNS {
        let c1 = acp::SessionNotification::new(
            info.id.clone(),
            acp::SessionUpdate::UserMessageChunk(
                acp::ContentChunk::new(
                    acp::ContentBlock::Text(
                        acp::TextContent::new(format!("turn {i} part1 ")),
                    ),
                ),
            ),
        );
        let c2 = acp::SessionNotification::new(
            info.id.clone(),
            acp::SessionUpdate::UserMessageChunk(
                acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new(format!("part2"))),
                ),
            ),
        );
        let agent = acp::SessionNotification::new(
            info.id.clone(),
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(
                    acp::ContentBlock::Text(
                        acp::TextContent::new(
                            format!(
                        "agent reply {i} with lots of content xxxxxx"
                    ),
                        ),
                    ),
                ),
            ),
        );
        adapter.append_update(&info, &SessionUpdate::Acp(Box::new(c1))).await.unwrap();
        adapter.append_update(&info, &SessionUpdate::Acp(Box::new(c2))).await.unwrap();
        adapter
            .append_update(&info, &SessionUpdate::Acp(Box::new(agent)))
            .await
            .unwrap();
    }
    let prompts = adapter.load_prompts_only(&info).await.unwrap();
    assert_eq!(
            prompts.len(),
            TURNS,
            "should extract exactly one merged prompt per turn"
        );
    assert_eq!(prompts[0], "turn 0 part1 part2");
    assert_eq!(
            prompts[TURNS - 1],
            format!("turn {} part1 part2", TURNS - 1)
        );
}
#[tokio::test]
async fn test_append_feedback_creates_file_and_persists() {
    use crate::session::persistence::{LocalFeedbackEntry, UserFeedbackEntry};
    use prod_mc_cli_chat_proxy_types::feedback_types::{
        ClientType, FeedbackSubmission, FeedbackType, RatingType,
    };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let user_entry = LocalFeedbackEntry::UserFeedback(UserFeedbackEntry {
        submitted_at: chrono::Utc::now(),
        session_id: "test-session-123".into(),
        turn_number: Some(3),
        solicited: false,
        request_id: None,
        dismissed: false,
        submission: Some(FeedbackSubmission {
            session_id: "test-session-123".into(),
            client_type: ClientType::Tui,
            feedback_type: FeedbackType::Rating,
            turn_number: Some(3),
            rating_type: Some(RatingType::Thumbs),
            rating_value: Some(1),
            model_id: Some("grok-3-fast".into()),
            resolved_model_id: Some("grok-4.5".into()),
            ..Default::default()
        }),
    });
    adapter.append_feedback(&info, &user_entry).await.unwrap();
    let dismiss_entry = LocalFeedbackEntry::UserFeedback(UserFeedbackEntry {
        submitted_at: chrono::Utc::now(),
        session_id: "test-session-123".into(),
        turn_number: None,
        solicited: true,
        request_id: Some("req-dismiss-1".into()),
        dismissed: true,
        submission: None,
    });
    adapter.append_feedback(&info, &dismiss_entry).await.unwrap();
    let feedback_path = adapter.feedback_file(&info);
    let content = tokio::fs::read_to_string(&feedback_path).await.unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "Expected 2 JSONL lines");
    let parsed0: LocalFeedbackEntry = serde_json::from_str(lines[0]).unwrap();
    assert!(matches!(parsed0, LocalFeedbackEntry::UserFeedback(_)));
    let parsed1: LocalFeedbackEntry = serde_json::from_str(lines[1]).unwrap();
    let LocalFeedbackEntry::UserFeedback(ref uf) = parsed1;
    assert!(uf.dismissed);
    assert!(uf.submission.is_none());
}
#[tokio::test]
async fn summary_provenance_survives_write_read_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("prov-rt"),
        cwd: "/test".to_string(),
    };
    let mut summary = adapter.init_session(&info, default_model_id()).await.unwrap();
    summary.fork_context_source = Some("forked".to_string());
    summary.fork_parent_prompt_id = Some("prompt-99".to_string());
    summary.session_kind = Some("subagent_fork".to_string());
    let json = serde_json::to_vec_pretty(&summary).unwrap();
    std::fs::write(adapter.session_dir(&info).join("summary.json"), json).unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(
            loaded.summary.fork_context_source.as_deref(),
            Some("forked")
        );
    assert_eq!(
            loaded.summary.fork_parent_prompt_id.as_deref(),
            Some("prompt-99")
        );
    assert_eq!(
            loaded.summary.session_kind.as_deref(),
            Some("subagent_fork")
        );
}
/// A model pin whose write fails stays pending, and the next summary write (not only a pick) lands it.
#[tokio::test]
async fn a_failed_model_pin_write_lands_with_the_next_summary_write() {
    use crate::session::storage::summary_write::SummaryPatch;
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("r116-pin"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.session_dir(&info).join("summary.json");
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"not json").unwrap();
    let pin = SummaryPatch { model_pinned: Some(true), ..Default::default() };
    assert!(adapter.apply_summary_patch(&info, pin).await.is_err(), "precondition: the pin write fails");
    std::fs::write(&path, &good).unwrap();
    let activity = SummaryPatch { record_activity: true, ..Default::default() };
    adapter.apply_summary_patch(&info, activity).await.unwrap();
    let on_disk: crate::session::persistence::Summary =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(on_disk.model_pinned, "the next summary write must land the failed pin");
    super::summary_defer::forget(&adapter.session_dir(&info));
}
#[tokio::test]
async fn summary_provenance_defaults_to_none() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let info = Info {
        id: acp::SessionId::new("prov-none"),
        cwd: "/test".to_string(),
    };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert!(loaded.summary.fork_context_source.is_none());
    assert!(loaded.summary.fork_parent_prompt_id.is_none());
}
#[tokio::test]
async fn init_session_stamps_configured_profile_on_new_session() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    fuigo_sandbox::set_configured_profile("workspace");
    let expected = fuigo_sandbox::configured_profile_name().map(String::from);
    let info = Info {
        id: acp::SessionId::new("new-sb"),
        cwd: "/new".to_string(),
    };
    let summary = adapter.init_session(&info, default_model_id()).await.unwrap();
    assert_eq!(summary.sandbox_profile, expected);
    let on_disk = adapter.read_summary_sync(&info).unwrap();
    assert_eq!(on_disk.sandbox_profile, expected);
}
/// Create a minimal on-disk session directory with a summary.json.
/// Returns the path to the session directory.
fn write_test_summary(
    root: &std::path::Path,
    cwd_encoded: &str,
    session_id: &str,
    updated_at: chrono::DateTime<chrono::Utc>,
    last_active_at: Option<chrono::DateTime<chrono::Utc>>,
    hidden: Option<bool>,
    session_kind: Option<&str>,
) -> PathBuf {
    let session_dir = root.join("sessions").join(cwd_encoded).join(session_id);
    std::fs::create_dir_all(&session_dir).unwrap();
    let summary = Summary {
        info: Info {
            id: acp::SessionId::new(session_id),
            cwd: urlencoding::decode(cwd_encoded).unwrap().into_owned(),
        },
        cwd_generation: 0,
        previous_cwd: None,
        pending_cwd_switch_reminder: None,
        cwd_switch_bookkeeping_generation: 0,
        session_summary: format!("summary for {session_id}"),
        created_at: updated_at,
        updated_at,
        num_messages: 1,
        num_chat_messages: 1,
        current_model_id: default_model_id(),
        parent_session_id: None,
        forked_at: None,
        collection_id: None,
        next_trace_turn: 0,
        chat_format_version: 0,
        prompt_display_cwd: None,
        session_kind: session_kind.map(|s| s.to_string()),
        fork_context_source: None,
        fork_parent_prompt_id: None,
        inherited_prefix_len: None,
        hidden,
        source_workspace_dir: None,
        git_root_dir: None,
        git_remotes: Vec::new(),
        head_commit: None,
        head_branch: None,
        request_id: None,
        fuigo_home: None,
        last_active_at,
        generated_title: None,
        title_is_manual: false,
        side_title: false,
        worktree_label: None,
        agent_name: None,
        workflow_child: None,
        session_tool_policy: Default::default(),
        sandbox_profile: None,
        sandbox_profile_explicit: false,
        permission_mode: None,
        reasoning_effort: None,
        context_window: None,
        last_turn_summary: None,
        last_turn_summary_prompt_id: None,
        last_recap: None,
        permission_policy: None,
        rules_cutoff: None,
        project_rules_cutoff: None,
        project_rules_root: None,
        model_pinned: false,
        auto_window: false,
    };
    let json = serde_json::to_vec_pretty(&summary).unwrap();
    std::fs::write(session_dir.join("summary.json"), json).unwrap();
    session_dir
}
#[test]
fn scan_session_dirs_returns_empty_for_explicit_mode() {
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(PathBuf::from("/fake"));
    assert_eq!(adapter.scan_session_dirs(None).unwrap(), (Vec::new(), 0));
}
#[test]
fn scan_session_dirs_returns_empty_when_no_sessions_dir() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    assert_eq!(adapter.scan_session_dirs(None).unwrap(), (Vec::new(), 0));
}
#[test]
fn scan_session_dirs_finds_all_sessions() {
    let tmp = TempDir::new().unwrap();
    let now = chrono::Utc::now();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/home/user/project");
    write_test_summary(tmp.path(), &cwd, "s1", now, None, None, None);
    write_test_summary(tmp.path(), &cwd, "s2", now, None, None, None);
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let (dirs, _) = adapter.scan_session_dirs(None).unwrap();
    assert_eq!(dirs.len(), 2);
}
#[test]
fn scan_session_dirs_filters_by_cwd() {
    let tmp = TempDir::new().unwrap();
    let now = chrono::Utc::now();
    let cwd_a = crate::util::fuigo_home::encode_cwd_dirname("/home/user/project-a");
    let cwd_b = crate::util::fuigo_home::encode_cwd_dirname("/home/user/project-b");
    write_test_summary(tmp.path(), &cwd_a, "s1", now, None, None, None);
    write_test_summary(tmp.path(), &cwd_b, "s2", now, None, None, None);
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let (a_dirs, _) = adapter.scan_session_dirs(Some("/home/user/project-a")).unwrap();
    assert_eq!(a_dirs.len(), 1);
    assert!(a_dirs[0].ends_with("s1"));
    let (all_dirs, _) = adapter.scan_session_dirs(None).unwrap();
    assert_eq!(all_dirs.len(), 2);
}
#[test]
fn scan_session_dirs_skips_non_directory_entries() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/project");
    let cwd_dir = tmp.path().join("sessions").join(&cwd);
    std::fs::create_dir_all(&cwd_dir).unwrap();
    std::fs::write(cwd_dir.join("stray-file.txt"), b"oops").unwrap();
    std::fs::create_dir(cwd_dir.join("real-session")).unwrap();
    std::fs::write(cwd_dir.join("real-session/summary.json"), b"{}").unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let (dirs, _) = adapter.scan_session_dirs(None).unwrap();
    assert_eq!(dirs.len(), 1);
    assert!(dirs[0].ends_with("real-session"));
}
#[tokio::test]
async fn list_sessions_recent_returns_most_recent_by_mtime() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/workspace");
    let t1 = chrono::Utc::now() - chrono::Duration::hours(3);
    let t2 = chrono::Utc::now() - chrono::Duration::hours(2);
    let t3 = chrono::Utc::now() - chrono::Duration::hours(1);
    let dir1 = write_test_summary(tmp.path(), &cwd, "old", t1, None, None, None);
    let dir2 = write_test_summary(tmp.path(), &cwd, "mid", t2, None, None, None);
    let dir3 = write_test_summary(tmp.path(), &cwd, "new", t3, None, None, None);
    set_mtime(&dir1.join("summary.json"), t1);
    set_mtime(&dir2.join("summary.json"), t2);
    set_mtime(&dir3.join("summary.json"), t3);
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(2).await.unwrap();
    assert_eq!(recent.len(), 2, "should return at most `limit` sessions");
    assert_eq!(recent[0].info.id, acp::SessionId::new("new"));
    assert_eq!(recent[1].info.id, acp::SessionId::new("mid"));
}
#[tokio::test]
async fn list_sessions_recent_excludes_hidden_sessions() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/workspace");
    let now = chrono::Utc::now();
    write_test_summary(tmp.path(), &cwd, "visible", now, None, None, None);
    write_test_summary(tmp.path(), &cwd, "hidden-explicit", now, None, Some(true), None);
    write_test_summary(
        tmp.path(),
        &cwd,
        "hidden-subagent",
        now,
        None,
        None,
        Some("subagent"),
    );
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(100).await.unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].info.id, acp::SessionId::new("visible"));
}
#[tokio::test]
async fn list_sessions_recent_excludes_unused_optimistic_husks() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/workspace");
    let now = chrono::Utc::now();
    write_test_summary(tmp.path(), &cwd, "real", now, None, None, None);
    let husk_dir = write_test_summary(tmp.path(), &cwd, "husk", now, None, None, None);
    let husk_path = husk_dir.join("summary.json");
    let mut husk: Summary = serde_json::from_slice(&std::fs::read(&husk_path).unwrap()).unwrap();
    husk.num_messages = 0;
    husk.num_chat_messages = 0;
    husk.session_summary.clear();
    std::fs::write(&husk_path, serde_json::to_vec_pretty(&husk).unwrap()).unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(100).await.unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(
        recent.first().map(|s| &s.info.id),
        Some(&acp::SessionId::new("real"))
    );
}
#[tokio::test]
async fn list_sessions_recent_skips_headless_without_shorting_the_page() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/workspace");
    let now = chrono::Utc::now();
    let times: Vec<_> = (0..4).map(|i| now - chrono::Duration::hours(i)).collect();
    for (i, (id, kind)) in [
        ("h-new", Some("headless")),
        ("h-mid", Some("headless")),
        ("i-old", None),
        ("i-older", None),
    ]
        .into_iter()
        .enumerate()
    {
        let dir = write_test_summary(tmp.path(), &cwd, id, times[i], None, None, kind);
        set_mtime(&dir.join("summary.json"), times[i]);
    }
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(2).await.unwrap();
    let ids: Vec<&str> = recent.iter().map(|s| s.info.id.0.as_ref()).collect();
    assert_eq!(
            ids,
            ["i-old", "i-older"],
            "headless rows are skipped and their slots refilled from older candidates"
        );
}
#[tokio::test]
async fn list_sessions_recent_bounds_reads_on_headless_dominated_store() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/workspace");
    let now = chrono::Utc::now();
    let newest_interactive = 40;
    for i in 0..50 {
        let id = format!("s{i}");
        let kind = (i != newest_interactive).then_some("headless");
        let ts = now - chrono::Duration::minutes(i);
        let dir = write_test_summary(tmp.path(), &cwd, &id, ts, None, None, kind);
        set_mtime(&dir.join("summary.json"), ts);
    }
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(2).await.unwrap();
    assert!(
            recent.is_empty(),
            "interactive rows past the read bound must not force a full scan"
        );
}
#[tokio::test]
async fn list_sessions_recent_empty_dir() {
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(10).await.unwrap();
    assert!(recent.is_empty());
}
#[tokio::test]
async fn list_sessions_sorts_by_last_active_at_over_updated_at() {
    let tmp = TempDir::new().unwrap();
    let cwd_path = "/ws/resume-sort";
    let cwd = crate::util::fuigo_home::encode_cwd_dirname(cwd_path);
    let now = chrono::Utc::now();
    write_test_summary(
        tmp.path(),
        &cwd,
        "stale_activity",
        now,
        Some(now - chrono::Duration::hours(20)),
        None,
        None,
    );
    write_test_summary(
        tmp.path(),
        &cwd,
        "recent_activity",
        now - chrono::Duration::hours(10),
        Some(now - chrono::Duration::hours(1)),
        None,
        None,
    );
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let listed = adapter.list_sessions(Some(cwd_path)).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].info.id, acp::SessionId::new("recent_activity"));
    assert_eq!(listed[1].info.id, acp::SessionId::new("stale_activity"));
}
#[tokio::test]
async fn list_sessions_recent_sorts_by_updated_at() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/ws");
    let now = chrono::Utc::now();
    let t_old = now - chrono::Duration::hours(10);
    let t_new = now;
    write_test_summary(tmp.path(), &cwd, "a-old", t_old, None, None, None);
    write_test_summary(tmp.path(), &cwd, "b-new", t_new, None, None, None);
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(10).await.unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].info.id, acp::SessionId::new("b-new"));
    assert_eq!(recent[1].info.id, acp::SessionId::new("a-old"));
}
#[tokio::test]
async fn list_sessions_recent_spans_multiple_workspaces() {
    let tmp = TempDir::new().unwrap();
    let cwd_a = crate::util::fuigo_home::encode_cwd_dirname("/project-a");
    let cwd_b = crate::util::fuigo_home::encode_cwd_dirname("/project-b");
    let now = chrono::Utc::now();
    write_test_summary(
        tmp.path(),
        &cwd_a,
        "a1",
        now - chrono::Duration::hours(1),
        None,
        None,
        None,
    );
    write_test_summary(tmp.path(), &cwd_b, "b1", now, None, None, None);
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(10).await.unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].info.id, acp::SessionId::new("b1"));
    assert_eq!(recent[1].info.id, acp::SessionId::new("a1"));
}
#[tokio::test]
async fn list_sessions_recent_skips_corrupt_summary() {
    let tmp = TempDir::new().unwrap();
    let cwd = crate::util::fuigo_home::encode_cwd_dirname("/ws");
    let now = chrono::Utc::now();
    write_test_summary(tmp.path(), &cwd, "good", now, None, None, None);
    let bad_dir = tmp.path().join("sessions").join(&cwd).join("bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("summary.json"), b"not valid json!!!").unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let recent = adapter.list_sessions_recent(10).await.unwrap();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].info.id, acp::SessionId::new("good"));
}
fn set_mtime(path: &std::path::Path, time: chrono::DateTime<chrono::Utc>) {
    use std::time::{Duration, UNIX_EPOCH};
    let secs = time.timestamp() as u64;
    let system_time = UNIX_EPOCH + Duration::from_secs(secs);
    let mtime = filetime::FileTime::from_system_time(system_time);
    filetime::set_file_mtime(path, mtime).unwrap();
}
fn test_png_bytes() -> Vec<u8> {
    use image::{ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(
        32,
        32,
        Rgba([10, 20, 30, 255]),
    );
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
    buf
}
fn test_jpeg_bytes() -> Vec<u8> {
    use image::codecs::jpeg::JpegEncoder;
    use image::{DynamicImage, ImageBuffer, Rgb};
    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(
        64,
        64,
        |x, y| Rgb([(x ^ y) as u8, x as u8, y as u8]),
    );
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, 85)
        .encode_image(&DynamicImage::ImageRgb8(img))
        .unwrap();
    buf
}
fn image_data_uri(mime: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
}
#[test]
fn strip_invalid_images_valid_data_uri_passes() {
    let url = image_data_uri("image/png", &test_png_bytes());
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Text {
                text: "look".into(),
            },
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 0);
    assert!(matches!(&items[0], ConversationItem::User(u) if u.content.len() == 2));
    assert!(matches!(&items[0], ConversationItem::User(u)
            if matches!(&u.content[1], ContentPart::Image { .. })));
}
#[test]
fn strip_invalid_images_corrupt_base64_stripped() {
    let url = "data:image/png;base64,!!!not-valid-base64!!!".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Text {
                text: "look".into(),
            },
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
    if let ConversationItem::User(u) = &items[0] {
        assert_eq!(u.content.len(), 2);
        assert!(
                matches!(&u.content[1], ContentPart::Text { text } if text.contains("invalid data"))
            );
    } else {
        panic!("expected User");
    }
}
#[test]
fn strip_invalid_images_malformed_data_uri_no_base64_marker() {
    let url = "data:image/png,rawbytes".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
    assert!(matches!(
            &items[0],
            ConversationItem::User(u) if matches!(&u.content[0], ContentPart::Text { .. })
        ));
}
#[test]
fn strip_invalid_images_malformed_data_uri_no_comma() {
    let url = "data:image/png;base64".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
}
#[test]
fn strip_invalid_images_http_url_untouched() {
    let url = "https://example.com/photo.jpg".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image {
                url: url.clone().into(),
            },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 0);
    assert!(matches!(
            &items[0],
            ConversationItem::User(u) if matches!(&u.content[0], ContentPart::Image { url: u } if u.as_ref() == "https://example.com/photo.jpg")
        ));
}
#[test]
fn strip_invalid_images_oversized_stripped() {
    use base64::Engine as _;
    let huge = vec![0u8; MAX_LOADED_IMAGE_BYTES + 1];
    let payload = base64::engine::general_purpose::STANDARD.encode(&huge);
    let url = format!("data:image/jpeg;base64,{payload}");
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
}
#[test]
fn strip_invalid_images_mixed_valid_and_invalid() {
    let valid_url = image_data_uri("image/png", &test_png_bytes());
    let invalid_url = "data:image/png;base64,!!!corrupt!!!".to_string();
    let http_url = "https://example.com/img.png".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Text {
                text: "check these".into(),
            },
            ContentPart::Image {
                url: valid_url.clone().into(),
            },
            ContentPart::Image {
                url: invalid_url.into(),
            },
            ContentPart::Image {
                url: http_url.into(),
            },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
    if let ConversationItem::User(u) = &items[0] {
        assert_eq!(u.content.len(), 4);
        assert!(
                matches!(&u.content[0], ContentPart::Text { text } if text.as_ref() == "check these")
            );
        assert!(
                matches!(&u.content[1], ContentPart::Image { url } if url.as_ref() == valid_url.as_str())
            );
        assert!(
                matches!(&u.content[2], ContentPart::Text { text } if text.contains("invalid data"))
            );
        assert!(
                matches!(&u.content[3], ContentPart::Image { url } if url.as_ref() == "https://example.com/img.png")
            );
    } else {
        panic!("expected User");
    }
}
#[test]
fn strip_invalid_images_non_user_items_untouched() {
    let mut items = vec![
            ConversationItem::system("system prompt"),
            ConversationItem::assistant("response"),
            ConversationItem::tool_result("call_1", "result"),
        ];
    assert_eq!(strip_invalid_images(&mut items), 0);
    assert_eq!(items.len(), 3);
}
/// The read_file inline-attach shape: the poisoned image lives in `ToolResultItem.images`, not in a user part.
/// Invalid entries are removed; valid ones survive.
#[test]
fn strip_invalid_images_heals_tool_result_images() {
    let mut png16 = Vec::new();
    image::ImageBuffer::from_pixel(16, 16, image::Rgba([9u8, 9, 9, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png16), image::ImageFormat::Png)
        .unwrap();
    let bad_url = image_data_uri("image/png", &png16);
    let good_url = image_data_uri("image/png", &test_png_bytes());
    let mut items = vec![ConversationItem::tool_result_with_images(
            "call_1".to_string(),
            "Read image file: icon.png".to_string(),
            vec![
                ContentPart::Image {
                    url: good_url.clone().into(),
                },
                ContentPart::Image {
                    url: bad_url.into(),
                },
            ],
        )];
    assert_eq!(strip_invalid_images(&mut items), 1);
    let ConversationItem::ToolResult(t) = &items[0] else {
        panic!("expected ToolResult");
    };
    assert_eq!(t.images.len(), 1, "only the invalid image is removed");
    assert!(
            matches!(&t.images[0], ContentPart::Image { url } if url.as_ref() == good_url.as_str())
        );
}
#[test]
fn loading_a_tool_result_keeps_its_refused_picture_omitted() {
    let bad = "data:image/png;base64,!!!";
    let refused = std::sync::Arc::<str>::from("https://example.test/refused.png");
    let good = "https://example.test/keep.png";
    let mut result = ConversationItem::tool_result_with_images(
        "call_1",
        "Read images",
        vec![
            ContentPart::Image { url: bad.into() },
            ContentPart::Image {
                url: refused.clone(),
            },
            ContentPart::Image { url: good.into() },
        ],
    );
    result.mark_rejected_images(&[refused]);
    let line = serde_json::to_string(&result).unwrap();
    let mut loaded = load_lines(&[&line]);
    ConversationItem::omit_rejected_images(&mut loaded);
    assert!(matches!(
        loaded[0].image_parts(),
        [ContentPart::Image { url }] if url.as_ref() == good
    ));
}

#[test]
fn strip_invalid_images_empty_conversation() {
    let mut items: Vec<ConversationItem> = vec![];
    assert_eq!(strip_invalid_images(&mut items), 0);
}
#[test]
fn strip_invalid_images_empty_payload_stripped() {
    let url = "data:image/png;base64,".to_string();
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
}
#[test]
fn strip_invalid_images_case_insensitive_base64_marker() {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::STANDARD.encode(test_png_bytes());
    let url = format!("data:image/png;Base64,{payload}");
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 0);
    assert!(matches!(
            &items[0],
            ConversationItem::User(u) if matches!(&u.content[0], ContentPart::Image { .. })
        ));
}
/// Regression: a truncated JPEG persisted into history must be stripped at load so resuming recovers.
#[test]
fn strip_invalid_images_truncated_jpeg_stripped() {
    let mut jpeg = test_jpeg_bytes();
    jpeg.truncate(jpeg.len() / 2);
    let url = image_data_uri("image/jpeg", &jpeg);
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Text {
                text: "[Image extracted from tool result above]".into(),
            },
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
    assert!(matches!(
            &items[0],
            ConversationItem::User(u)
                if matches!(&u.content[1], ContentPart::Text { text } if text.contains("invalid data"))
        ));
}
#[test]
fn strip_invalid_images_truncated_png_stripped() {
    let mut png = test_png_bytes();
    png.truncate(png.len() / 2);
    let url = image_data_uri("image/png", &png);
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
}
#[test]
fn strip_invalid_images_complete_jpeg_kept() {
    let url = image_data_uri("image/jpeg", &test_jpeg_bytes());
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 0);
}
/// Regression: an image below the pixel floor persisted into history must be stripped at load.
#[test]
fn strip_invalid_images_below_pixel_floor_stripped() {
    use image::{ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(
        16,
        16,
        Rgba([10, 20, 30, 255]),
    );
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let url = image_data_uri("image/png", &png);
    let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Image { url: url.into() },
        ])];
    assert_eq!(strip_invalid_images(&mut items), 1);
}
/// Write a chat_history.jsonl with the given lines into a fresh session dir.
/// Then call `read_chat_history_sync` and return the resulting `ConversationItem`s.
/// Exercises the real on-read upgrade path end-to-end (loader, serde, and fuigo_sampling_types::upgrade_legacy_reasoning).
fn load_lines(lines: &[&str]) -> Vec<ConversationItem> {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let chat_path = adapter.chat_file(&info);
    std::fs::create_dir_all(chat_path.parent().unwrap()).unwrap();
    std::fs::write(&chat_path, lines.join("\n") + "\n").unwrap();
    adapter.read_chat_history_sync(chat_path, CHAT_FORMAT_VERSION).unwrap()
}
/// Real-shape legacy fixture from a web-search session.
/// The assistant carries `reasoning: { text, encrypted, id }` inline, the legacy fuigo-build / Opus / chat-completions shape.
/// BackendToolCall sits as its own sibling line (it was already a sibling variant in the legacy shape).
#[test]
fn read_chat_history_upgrades_legacy_singular_reasoning_to_sibling() {
    let items = load_lines(
        &[
            r#"{"type":"system","content":"You are helpful."}"#,
            r#"{"type":"user","content":[{"type":"text","text":"cats and dogs"}]}"#,
            r#"{"type":"backend_tool_call","kind":{"tool_type":"web_search","id":"ws_legacy_1","status":"completed","action":{"type":"search","query":"cats and dogs","sources":[]}}}"#,
            r#"{"type":"assistant","content":"results...","reasoning":{"text":"the results are about cats","encrypted":"enc-blob","id":"rs_legacy"},"model_id":"fuigo-build"}"#,
        ],
    );
    assert_eq!(
            items.len(),
            5,
            "system + user + backend_tool_call + reconstructed reasoning + assistant"
        );
    match &items[3] {
        ConversationItem::Reasoning(r) => {
            assert_eq!(r.id, "rs_legacy");
            assert_eq!(r.encrypted_content.as_deref(), Some("enc-blob"));
            let fuigo_sampling_types::rs::SummaryPart::SummaryText(s) = &r.summary[0];
            assert_eq!(s.text, "the results are about cats");
        }
        other => panic!("expected reconstructed Reasoning at index 3, got {other:?}"),
    }
    assert!(matches!(items[4], ConversationItem::Assistant(_)));
}
/// The `raw_output`-era shape: `raw_output: Vec<OutputItem>` on the assistant.
/// N parallel `tco_*` reasoning blobs survive as N sibling items, in emission order, interleaved with backend tool calls.
#[test]
fn read_chat_history_upgrades_raw_output_parallel_tco_reasoning() {
    let lines = [
        r#"{"type":"system","content":"sys"}"#,
        r#"{"type":"user","content":[{"type":"text","text":"q"}]}"#,
        r#"{"type":"backend_tool_call","kind":{"tool_type":"web_search","id":"ws_1","status":"completed","action":{"type":"search","query":"q1","sources":[]}}}"#,
        r#"{"type":"backend_tool_call","kind":{"tool_type":"web_search","id":"ws_2","status":"completed","action":{"type":"search","query":"q2","sources":[]}}}"#,
        r#"{"type":"assistant","content":"answer","tool_calls":[],"raw_output":[{"type":"reasoning","id":"tco_1","summary":[],"encrypted_content":"e1"},{"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"q1","sources":[]}},{"type":"reasoning","id":"tco_2","summary":[],"encrypted_content":"e2"},{"type":"web_search_call","id":"ws_2","status":"completed","action":{"type":"search","query":"q2","sources":[]}},{"type":"reasoning","id":"rs_main","summary":[{"type":"summary_text","text":"final"}]},{"type":"message","id":"m1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"answer","annotations":[]}]}]}"#,
    ];
    let items = load_lines(&lines);
    let kinds: Vec<&'static str> = items
        .iter()
        .map(|i| match i {
            ConversationItem::System(_) => "system",
            ConversationItem::User(_) => "user",
            ConversationItem::Assistant(_) => "assistant",
            ConversationItem::ToolResult(_) => "tool_result",
            ConversationItem::BackendToolCall(_) => "backend_tool_call",
            ConversationItem::Reasoning(_) => "reasoning",
        })
        .collect();
    assert_eq!(
            kinds,
            vec![
                "system",
                "user",
                "backend_tool_call",
                "backend_tool_call",
                "reasoning",
                "reasoning",
                "reasoning",
                "assistant",
            ],
        );
    let reasoning_ids: Vec<&str> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::Reasoning(r) => Some(r.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning_ids, vec!["tco_1", "tco_2", "rs_main"]);
}
/// Hybrid file: legacy-shape turns at the front of the file, new-shape turns appended at the back.
/// That is the realistic shape when a user loads an old session with a new binary and takes another turn.
/// Verifies:
///
/// 1. The legacy turn's `reasoning` field is reconstructed as a sibling *before* the legacy assistant.
/// 2. The post-PR sibling Reasoning row passes through unchanged and lands before the post-PR assistant (no double-emission).
/// 3. `sibling_btc_ids_seen` tracks ids across the boundary.
///    A (hypothetical) later legacy assistant's raw_output may list an id that already appeared as a post-PR sibling row.
///    That BackendToolCall does not get re-emitted.
/// 4. Final item order is a uniform sibling-shape `Vec<ConversationItem>` that downstream code can replay without knowing about the seam.
#[test]
fn read_chat_history_handles_hybrid_legacy_and_post_pr_lines() {
    let items = load_lines(
        &[
            r#"{"type":"system","content":"sys"}"#,
            r#"{"type":"user","content":[{"type":"text","text":"q1"}]}"#,
            r#"{"type":"backend_tool_call","kind":{"tool_type":"web_search","id":"ws_legacy_1","status":"completed","action":{"type":"search","query":"q1","sources":[]}}}"#,
            r#"{"type":"assistant","content":"a1","reasoning":{"text":"legacy thinking","encrypted":"enc","id":"rs_legacy"},"model_id":"fuigo-build"}"#,
            r#"{"type":"user","content":[{"type":"text","text":"q2"}]}"#,
            r#"{"type":"reasoning","id":"rs_postpr","summary":[{"type":"summary_text","text":"new thinking"}]}"#,
            r#"{"type":"backend_tool_call","kind":{"tool_type":"web_search","id":"ws_postpr","status":"completed","action":{"type":"search","query":"q2","sources":[]}}}"#,
            r#"{"type":"assistant","content":"a2","model_id":"fuigo-build"}"#,
        ],
    );
    let kinds: Vec<&'static str> = items
        .iter()
        .map(|i| match i {
            ConversationItem::System(_) => "system",
            ConversationItem::User(_) => "user",
            ConversationItem::Assistant(_) => "assistant",
            ConversationItem::ToolResult(_) => "tool_result",
            ConversationItem::BackendToolCall(_) => "backend_tool_call",
            ConversationItem::Reasoning(_) => "reasoning",
        })
        .collect();
    assert_eq!(
            kinds,
            vec![
                // Turn 1 (legacy lifted)
                "system",
                "user",
                "backend_tool_call", // ws_legacy_1 (passthrough sibling row)
                "reasoning",         // reconstructed from assistant.reasoning
                "assistant",         // legacy assistant with legacy fields stripped
                // Turn 2 (post-PR passthrough)
                "user",
                "reasoning",         // passthrough sibling
                "backend_tool_call", // passthrough sibling
                "assistant",
            ],
            "hybrid file produces uniform sibling-shape output with no \
             cross-boundary corruption"
        );
    let reasoning_ids: Vec<&str> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::Reasoning(r) => Some(r.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning_ids, vec!["rs_legacy", "rs_postpr"]);
    let btc_ids: Vec<&str> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::BackendToolCall(b) => Some(b.id()),
            _ => None,
        })
        .collect();
    assert_eq!(btc_ids, vec!["ws_legacy_1", "ws_postpr"]);
    let ConversationItem::Assistant(legacy_assistant) = &items[4] else {
        panic!("expected legacy assistant at index 4");
    };
    assert_eq!(legacy_assistant.content.as_ref(), "a1");
    assert_eq!(
            legacy_assistant.model_id.as_deref(),
            Some("fuigo-build"),
            "model_id preserved across the upgrade"
        );
    let ConversationItem::Reasoning(reconstructed) = &items[3] else {
        panic!("expected reconstructed Reasoning at index 3");
    };
    assert_eq!(reconstructed.id, "rs_legacy");
    assert_eq!(reconstructed.encrypted_content.as_deref(), Some("enc"));
    let fuigo_sampling_types::rs::SummaryPart::SummaryText(s) = &reconstructed
        .summary[0];
    assert_eq!(s.text, "legacy thinking");
}
/// Sessions already in the new shape are unchanged by the loader.
#[test]
fn read_chat_history_is_idempotent_on_post_pr_sessions() {
    let items = load_lines(
        &[
            r#"{"type":"system","content":"sys"}"#,
            r#"{"type":"user","content":[{"type":"text","text":"q"}]}"#,
            r#"{"type":"reasoning","id":"rs_x","summary":[{"type":"summary_text","text":"thought"}]}"#,
            r#"{"type":"assistant","content":"a","model_id":"fuigo-build"}"#,
        ],
    );
    let kinds: Vec<&'static str> = items
        .iter()
        .map(|i| match i {
            ConversationItem::System(_) => "system",
            ConversationItem::User(_) => "user",
            ConversationItem::Assistant(_) => "assistant",
            ConversationItem::ToolResult(_) => "tool_result",
            ConversationItem::BackendToolCall(_) => "backend_tool_call",
            ConversationItem::Reasoning(_) => "reasoning",
        })
        .collect();
    assert_eq!(kinds, vec!["system", "user", "reasoning", "assistant"]);
}
/// A resumed Anthropic-protocol session replays every thinking and redacted_thinking block of a message unchanged:
/// the loader must keep each sibling, in order, with its own signature.
#[test]
fn read_chat_history_keeps_every_thinking_and_redacted_block_in_order() {
    use fuigo_sampling_types::{redacted_thinking_item, synthesized_reasoning_item};
    let mut first = synthesized_reasoning_item("first");
    first.encrypted_content = Some("sig-1".to_owned());
    let mut second = synthesized_reasoning_item("second");
    second.encrypted_content = Some("sig-2".to_owned());
    let stored = [
        ConversationItem::user("go"),
        ConversationItem::Reasoning(first),
        ConversationItem::Reasoning(redacted_thinking_item("opaque-blob")),
        ConversationItem::Reasoning(second),
        ConversationItem::assistant("done"),
    ];
    let lines: Vec<String> = stored
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let items = load_lines(&line_refs);
    assert_eq!(items.len(), 5, "{items:#?}");
    let sigs: Vec<Option<&str>> = items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::Reasoning(r) => Some(r.encrypted_content.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(sigs, vec![Some("sig-1"), Some("opaque-blob"), Some("sig-2")]);
    let ConversationItem::Reasoning(mid) = &items[2] else {
        panic!("item 2 must be Reasoning");
    };
    assert!(fuigo_sampling_types::is_redacted_thinking_item(mid));
}
/// Set up a session dir with a raw `chat_history.jsonl` and return (adapter, chat path, loaded items).
fn load_raw_chat(
    temp_dir: &TempDir,
    raw: &[u8],
) -> (JsonlStorageAdapter, PathBuf, Vec<ConversationItem>) {
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let chat_path = adapter.chat_file(&info);
    std::fs::create_dir_all(chat_path.parent().unwrap()).unwrap();
    std::fs::write(&chat_path, raw).unwrap();
    let items = adapter
        .read_chat_history_sync(chat_path.clone(), CHAT_FORMAT_VERSION)
        .unwrap();
    (adapter, chat_path, items)
}
fn user_text(items: &[ConversationItem]) -> Vec<String> {
    items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) => {
                u.content
                    .iter()
                    .find_map(|p| match p {
                        ContentPart::Text { text } => Some(text.to_string()),
                        _ => None,
                    })
            }
            _ => None,
        })
        .collect()
}
/// S2: a record the at-rest layer withheld (its marker, or `{}` when the marker itself
/// matched) is a known placeholder: dropped on load with no skipped-line report and no quarantine copy, and the records
/// around it load.
#[test]
fn read_chat_history_drops_withheld_records_without_quarantine() {
    let good_1 = r#"{"type":"user","content":[{"type":"text","text":"first"}]}"#;
    let good_2 = r#"{"type":"user","content":[{"type":"text","text":"second"}]}"#;
    let marker = fuigo_secrets::at_rest::WITHHELD_MARKER;
    let raw = format!("{good_1}\n{marker}\n{{}}\n{good_2}\n");
    let temp_dir = TempDir::new().unwrap();
    let (adapter, chat_path, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(user_text(&items), vec!["first", "second"]);
    assert!(!chat_path.with_extension("jsonl.corrupt").exists(), "a withheld record is not corruption");
    let (_, skipped) = adapter
        .read_chat_history_counting_sync(chat_path.clone(), CHAT_FORMAT_VERSION)
        .unwrap();
    assert_eq!(skipped, 0, "a withheld record is not a skipped line");
}
/// Astra code review High 2: a tool call whose id is a recorded value, and whose arguments and result mention it, is
/// written through the adapter and loaded back (a resume): the call and its result keep one shared id that is not the
/// value, nothing is dropped or quarantined, and the value is nowhere in the file.
#[tokio::test]
async fn a_recorded_tool_call_id_keeps_its_pairing_across_a_resume() {
    let id_value = concat!("call_", "Zq8Wv3Lm9Tx2");
    fuigo_secrets::at_rest::record(id_value);
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let items = [
        ConversationItem::user("run it"),
        ConversationItem::assistant_tool_calls(vec![fuigo_sampling_types::ToolCall {
            id: id_value.into(),
            name: "run_terminal_cmd".to_owned(),
            arguments: format!(r#"{{"command":"echo {id_value}"}}"#).into(),
        }]),
        ConversationItem::tool_result(id_value, format!("printed {id_value}")),
        ConversationItem::user("next"),
    ];
    for item in &items {
        adapter.append_chat_message(&info, item).await.unwrap();
    }
    let chat_path = adapter.chat_file(&info);
    let on_disk = std::fs::read_to_string(&chat_path).unwrap();
    assert!(!on_disk.contains(id_value), "{on_disk}");
    let loaded = adapter
        .read_chat_history_sync(chat_path.clone(), CHAT_FORMAT_VERSION)
        .unwrap();
    assert_eq!(loaded.len(), items.len(), "{on_disk}");
    assert!(!chat_path.with_extension("jsonl.corrupt").exists());
    let call_ids: Vec<String> = loaded
        .iter()
        .flat_map(|i| match i {
            ConversationItem::Assistant(a) => a.tool_calls.iter().map(|c| c.id.to_string()).collect(),
            _ => Vec::new(),
        })
        .collect();
    let result_ids: Vec<String> = loaded
        .iter()
        .filter_map(|i| match i {
            ConversationItem::ToolResult(r) => Some(r.tool_call_id.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(call_ids.len(), 1);
    assert_eq!(call_ids, result_ids, "the call and its result still pair");
    assert_ne!(call_ids[0], id_value);
}
/// Sean's S2 decision (schema words): with a recorded value equal to the `backend_tool_call` tag, a conversation written
/// through the adapter, and a raw pre-S2 copy of it imported the way a fork and a load repair import it, all deserialize
/// after a resume: the tags stay, every string value equal to the word is redacted, and the two calls keep their ids.
#[tokio::test]
async fn a_recorded_schema_word_keeps_conversations_loadable_after_copies_and_resume() {
    let word = "backend_tool_call";
    fuigo_secrets::at_rest::record(word);
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let call = |id: &str| -> ConversationItem {
        serde_json::from_str(&format!(
            r#"{{"type":"backend_tool_call","kind":{{"tool_type":"web_search","id":"{id}","status":"completed","action":{{"type":"search","query":"{word}","sources":[]}}}}}}"#
        ))
        .unwrap()
    };
    let items = [
        ConversationItem::user(word),
        call("ws_a"),
        call("ws_b"),
        ConversationItem::assistant(format!("found {word}")),
    ];
    for item in &items {
        adapter.append_chat_message(&info, item).await.unwrap();
    }
    let legacy = temp_dir.path().join("legacy.jsonl");
    let raw: String = items
        .iter()
        .map(|i| serde_json::to_string(i).unwrap() + "\n")
        .collect();
    std::fs::write(&legacy, &raw).unwrap();
    let copies = temp_dir.path().join("copies");
    let writer = fuigo_session_writer::SessionWriter::try_claim("s2-schema-copies", &copies).unwrap();
    for rel in ["chat_history.jsonl", "chat_history.jsonl.pre-repair.0191.tmp"] {
        writer.copy_in_sync(&legacy, rel).unwrap();
    }
    /// Every string under `v` that holds the word is a tag (`type`, `tool_type`, `kind`) equal to it.
    fn only_labels(v: &serde_json::Value, key: &str, word: &str) -> bool {
        match v {
            serde_json::Value::String(s) => {
                !s.contains(word) || (matches!(key, "type" | "tool_type" | "kind") && s == word)
            }
            serde_json::Value::Array(a) => a.iter().all(|x| only_labels(x, key, word)),
            serde_json::Value::Object(o) => o.iter().all(|(k, x)| only_labels(x, k, word)),
            _ => true,
        }
    }
    for path in [
        adapter.chat_file(&info),
        copies.join("chat_history.jsonl"),
        copies.join("chat_history.jsonl.pre-repair.0191.tmp"),
    ] {
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(only_labels(&v, "", word), "{}: {line}", path.display());
        }
        let loaded = adapter
            .read_chat_history_sync(path.clone(), CHAT_FORMAT_VERSION)
            .unwrap();
        let shape: Vec<String> = loaded
            .iter()
            .map(|i| match i {
                ConversationItem::BackendToolCall(b) => format!("call {}", b.id()),
                ConversationItem::User(_) => "user".to_owned(),
                ConversationItem::Assistant(_) => "assistant".to_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            ["user", "call ws_a", "call ws_b", "assistant"],
            "{}: {text}",
            path.display()
        );
    }
}

/// Fable code review #6 (1.0.47 S2): a whole-file store the at-rest layer replaced by its marker reads as absent, not as
/// corruption: `summary.json` is rebuilt (the session still loads), `plan.json` and `usage.json` read as none.
#[tokio::test]
async fn withheld_whole_file_stores_read_as_absent() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let marker = fuigo_secrets::at_rest::WITHHELD_MARKER;
    for file in [adapter.summary_file(&info), adapter.plan_file(&info), adapter.usage_file(&info)] {
        std::fs::write(file, marker).unwrap();
    }
    let summary = adapter.read_summary_sync(&info).expect("a withheld summary is rebuilt");
    assert_eq!(summary.info.id, info.id);
    assert_eq!(summary.info.cwd, info.cwd);
    assert!(
        adapter
            .read_optional_json_sync::<TodoState>(&adapter.plan_file(&info))
            .unwrap()
            .is_none()
    );
    assert!(adapter.read_usage(&info).await.unwrap().is_none());
    let updated = adapter
        .update_usage(&info, None, Box::new(|current| {
            assert!(current.is_none(), "a withheld usage file starts afresh");
            crate::session::usage_file::SessionUsageFile::default()
        }))
        .await;
    assert!(updated.is_ok(), "{updated:?}");
}
/// 1.0.47 S2, design test 8: the rewind store is verbatim at rest, so after a restart (a fresh tracker reading the saved
/// points from disk) a rewind restores a `.env` holding a recorded value byte for byte.
#[tokio::test]
async fn a_rewind_after_restart_restores_a_dot_env_holding_a_value_byte_for_byte() {
    use fuigo_workspace::file_system::{AsyncFsWrapper, LocalFs};
    use fuigo_workspace::session::file_state::{
        FileSnapshot, FileStateTracker, FlexiblePath, RewindPoint, rewind_files,
    };
    let value = concat!("rw", "_live_DotEnv8KxQzP").to_owned();
    fuigo_secrets::at_rest::record(&value);
    let original = format!("DEPLOY_TOKEN={value}\nREGION=eu\n");
    let temp = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let env_path = workspace.path().join(".env");
    let adapter = JsonlStorageAdapter::with_root(temp.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let mut point = RewindPoint::new(0);
    point.add_snapshot(FileSnapshot::new_flexible(
        FlexiblePath::Absolute(env_path.clone()),
        Some(original.clone()),
    ));
    adapter.append_rewind_point(&info, &point).await.unwrap();
    // The agent then rewrote the file; the process restarts.
    std::fs::write(&env_path, "DEPLOY_TOKEN=changed\n").unwrap();
    let tracker = FileStateTracker::with_lazy_source(adapter.rewind_points_file(&info));
    let fs = AsyncFsWrapper::new(std::sync::Arc::new(LocalFs::new(
        workspace.path().to_path_buf(),
    )));
    let response = rewind_files(&tracker, &fs, 0).await;
    assert!(response.success, "{response:?}");
    assert_eq!(std::fs::read(&env_path).unwrap(), original.as_bytes());
}
/// A record torn mid-object (crash / ENOSPC mid-append) is skipped.
/// Every other record loads, and the damaged original is quarantined as `chat_history.jsonl.corrupt`.
#[test]
fn read_chat_history_skips_torn_line_and_quarantines_original() {
    let good_1 = r#"{"type":"user","content":[{"type":"text","text":"first"}]}"#;
    let torn = r#"{"type":"assistant","content":"partial answer that got cut off mid-wr"#;
    let good_2 = r#"{"type":"user","content":[{"type":"text","text":"second"}]}"#;
    let raw = format!("{good_1}\n{torn}\n{good_2}\n");
    let temp_dir = TempDir::new().unwrap();
    let (_, chat_path, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(
            user_text(&items),
            vec!["first", "second"],
            "records around the torn line must survive"
        );
    assert_eq!(items.len(), 2, "the torn record itself is dropped");
    let quarantine = chat_path.with_extension("jsonl.corrupt");
    assert_eq!(
            std::fs::read_to_string(&quarantine).unwrap(),
            raw,
            "original file must be preserved byte-for-byte for recovery"
        );
}
/// An image strip is destructive (re-persisted on spawn) and its verdicts are client-side heuristics.
/// The pre-strip original must therefore be quarantined exactly like a torn-line load, keeping a false drop recoverable.
#[test]
fn read_chat_history_quarantines_original_on_image_strip() {
    use base64::Engine as _;
    use image::{ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_pixel(
        16,
        16,
        Rgba([9u8, 9, 9, 255]),
    );
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
    let line = format!(r#"{{"type":"user","content":[{{"type":"image","url":"{url}"}}]}}"#);
    let raw = format!("{line}\n");
    let temp_dir = TempDir::new().unwrap();
    let (_, chat_path, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert!(matches!(
            &items[0],
            ConversationItem::User(u)
                if matches!(&u.content[0], ContentPart::Text { text } if text.contains("invalid data"))
        ));
    let quarantine = chat_path.with_extension("jsonl.corrupt");
    assert_eq!(
            std::fs::read_to_string(&quarantine).unwrap(),
            raw,
            "pre-strip original must be preserved for recovery"
        );
}
/// The pre-strip backup copies the live file once; the first copy wins so a later strip cannot overwrite the earliest (fullest) backup.
#[tokio::test]
async fn backup_chat_history_before_strip_copies_once() {
    let original = r#"{"type":"user","content":[{"type":"text","text":"with image"}]}"#;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let chat_path = adapter.chat_file(&info);
    std::fs::create_dir_all(chat_path.parent().unwrap()).unwrap();
    std::fs::write(&chat_path, original).unwrap();
    adapter.backup_chat_history_before_strip(&info).await.unwrap();
    let backup = chat_path.with_extension("jsonl.pre-strip");
    assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            original,
            "backup must capture the pre-strip file"
        );
    std::fs::write(&chat_path, "stripped").unwrap();
    adapter.backup_chat_history_before_strip(&info).await.unwrap();
    assert_eq!(
            std::fs::read_to_string(&backup).unwrap(),
            original,
            "first backup wins; a later strip must not overwrite it"
        );
}
/// The gate itself: when the backup cannot be written, the destructive rewrite must not run.
/// The live file keeps its images and the error surfaces to the caller.
#[tokio::test]
async fn strip_rewrite_gated_skips_rewrite_when_backup_fails() {
    let original = r#"{"type":"user","content":[{"type":"text","text":"with image"}]}"#;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    let chat_path = adapter.chat_file(&info);
    std::fs::create_dir_all(chat_path.parent().unwrap()).unwrap();
    std::fs::write(&chat_path, original).unwrap();
    std::fs::create_dir(chat_path.with_extension("jsonl.pre-strip.tmp")).unwrap();
    let result = crate::session::storage::strip_rewrite_gated(
            &adapter,
            &info,
            &[ConversationItem::user("stripped")],
        )
        .await;
    assert!(result.is_err(), "a failed backup must fail the strip");
    assert_eq!(
            std::fs::read_to_string(&chat_path).unwrap(),
            original,
            "the rewrite must not run when the backup failed"
        );
}
/// A missing chat file (fresh session, strip before first write) must not error or create a backup.
#[tokio::test]
async fn backup_chat_history_before_strip_noops_without_file() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.backup_chat_history_before_strip(&info).await.unwrap();
    assert!(
            !adapter
                .chat_file(&info)
                .with_extension("jsonl.pre-strip")
                .exists()
        );
}
/// The exact incident shape: a partial record with the next record appended straight onto it, no newline in between.
/// That is what the log-and-continue append path wrote before self-healing appends existed.
/// The merged line fails with "expected `,` or `}`" and is skipped; the load succeeds.
#[test]
fn read_chat_history_skips_merged_line_from_interrupted_append() {
    let good_1 = r#"{"type":"user","content":[{"type":"text","text":"kept"}]}"#;
    let partial = r#"{"type":"assistant","content":"cut mid-wri"#;
    let merged_onto = r#"{"type":"user","content":[{"type":"text","text":"lost"}]}"#;
    let good_2 = r#"{"type":"assistant","content":"after","model_id":"fuigo-build"}"#;
    let raw = format!("{good_1}\n{partial}{merged_onto}\n{good_2}\n");
    let temp_dir = TempDir::new().unwrap();
    let (_, _, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(items.len(), 2, "merged line dropped, neighbors kept");
    assert!(matches!(&items[0], ConversationItem::User(_)));
    assert!(
            matches!(&items[1], ConversationItem::Assistant(a) if a.content.as_ref() == "after")
        );
}
/// A line torn in the middle of a multi-byte UTF-8 codepoint must poison only itself, not the whole file.
/// (The old `read_to_string` failed the entire load with InvalidData on any invalid UTF-8 byte.)
#[test]
fn read_chat_history_skips_line_torn_mid_utf8_codepoint() {
    let good = r#"{"type":"user","content":[{"type":"text","text":"survives"}]}"#;
    let mut raw = Vec::new();
    raw.extend_from_slice(good.as_bytes());
    raw.push(b'\n');
    raw.extend_from_slice(br#"{"type":"assistant","content":"price: "#);
    raw.extend_from_slice(&[0xE2, 0x82]);
    raw.push(b'\n');
    let temp_dir = TempDir::new().unwrap();
    let (_, _, items) = load_raw_chat(&temp_dir, &raw);
    assert_eq!(user_text(&items), vec!["survives"]);
    assert_eq!(items.len(), 1);
}
/// Structurally valid JSON that decodes as neither ConversationItem nor legacy ChatRequestMessage is skipped, not fatal.
/// This covers schema drift and foreign writers.
#[test]
fn read_chat_history_skips_undecodable_but_valid_json_line() {
    let good = r#"{"type":"user","content":[{"type":"text","text":"kept"}]}"#;
    let raw = format!("[1,2,3]\n{good}\n");
    let temp_dir = TempDir::new().unwrap();
    let (_, _, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(user_text(&items), vec!["kept"]);
    assert_eq!(items.len(), 1);
}
/// A record torn at EOF with no trailing newline (crash artifact before any healing append ran) is skipped on read.
#[test]
fn read_chat_history_skips_torn_tail_without_trailing_newline() {
    let good = r#"{"type":"user","content":[{"type":"text","text":"kept"}]}"#;
    let raw = format!(r#"{good}{}"#, "\n{\"type\":\"assistant\",\"content\":\"cut");
    let temp_dir = TempDir::new().unwrap();
    let (_, _, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(user_text(&items), vec!["kept"]);
    assert_eq!(items.len(), 1);
}
/// First detection wins: a later read of a (differently) corrupt file must not clobber the original quarantine evidence.
#[test]
fn read_chat_history_quarantine_preserves_first_evidence() {
    let good = r#"{"type":"user","content":[{"type":"text","text":"kept"}]}"#;
    let first_corruption = format!("{good}\n{{\"type\":\"assistant\",\"content\":\"v1-torn\n");
    let temp_dir = TempDir::new().unwrap();
    let (adapter, chat_path, _) = load_raw_chat(&temp_dir, first_corruption.as_bytes());
    let quarantine = chat_path.with_extension("jsonl.corrupt");
    assert_eq!(
            std::fs::read_to_string(&quarantine).unwrap(),
            first_corruption
        );
    let second_corruption = format!("{good}\n{{\"type\":\"assistant\",\"content\":\"v2-torn\n");
    std::fs::write(&chat_path, &second_corruption).unwrap();
    adapter.read_chat_history_sync(chat_path.clone(), CHAT_FORMAT_VERSION).unwrap();
    assert_eq!(
            std::fs::read_to_string(&quarantine).unwrap(),
            first_corruption,
            "earliest corruption evidence must be preserved"
        );
}
/// Invalid UTF-8 in `updates.jsonl` poisons only its own line.
#[tokio::test]
async fn read_updates_jsonl_skips_invalid_utf8_line() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let notification = SessionUpdate::Acp(
        Box::new(
            acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(
                    acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new("hi".to_string())),
                    ),
                ),
            ),
        ),
    );
    adapter.append_update(&info, &notification).await.unwrap();
    let updates_path = adapter.updates_file(&info);
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&updates_path)
            .unwrap();
        f.write_all(&[0xE2, 0x82, b'\n']).unwrap();
    }
    let updates = adapter.read_updates_jsonl(updates_path).unwrap();
    assert_eq!(
            updates.len(),
            1,
            "valid line kept, invalid-UTF8 line skipped"
        );
}
/// A clean file must not leave a quarantine copy behind.
#[test]
fn read_chat_history_clean_file_writes_no_quarantine() {
    let good = r#"{"type":"user","content":[{"type":"text","text":"clean"}]}"#;
    let raw = format!("{good}\n");
    let temp_dir = TempDir::new().unwrap();
    let (_, chat_path, items) = load_raw_chat(&temp_dir, raw.as_bytes());
    assert_eq!(items.len(), 1);
    assert!(
            !chat_path.with_extension("jsonl.corrupt").exists(),
            "no corruption detected → no quarantine copy"
        );
}
/// Self-healing append: before writing the new record, a torn trailing line (a previous append crashed mid-write, no newline) is terminated.
/// The new record lands on its own line, and only the torn record is lost on the next load.
#[tokio::test]
async fn append_chat_message_terminates_torn_trailing_line() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chat_path = adapter.chat_file(&info);
    let good = r#"{"type":"user","content":[{"type":"text","text":"before crash"}]}"#;
    let torn = r#"{"type":"assistant","content":"cut mid-wr"#;
    std::fs::write(&chat_path, format!("{good}\n{torn}")).unwrap();
    adapter
        .append_chat_message(&info, &ConversationItem::user("after crash"))
        .await
        .unwrap();
    let raw = std::fs::read_to_string(&chat_path).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(
            lines.len(),
            3,
            "good + torn(terminated) + appended: {raw:?}"
        );
    assert_eq!(lines[1], torn, "torn record isolated on its own line");
    assert!(
            lines[2].contains("after crash"),
            "new record on a fresh line: {:?}",
            lines[2]
        );
    let items = adapter.read_chat_history_sync(chat_path, CHAT_FORMAT_VERSION).unwrap();
    assert_eq!(user_text(&items), vec!["before crash", "after crash"]);
}
/// Appending to a healthy file must not inject spurious blank lines.
#[tokio::test]
async fn append_chat_message_no_spurious_newlines_on_clean_tail() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::user("one")).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::user("two")).await.unwrap();
    let raw = std::fs::read_to_string(adapter.chat_file(&info)).unwrap();
    assert_eq!(raw.lines().count(), 2);
    assert!(!raw.contains("\n\n"), "no blank lines injected: {raw:?}");
    let items = adapter
        .read_chat_history_sync(adapter.chat_file(&info), CHAT_FORMAT_VERSION)
        .unwrap();
    assert_eq!(user_text(&items), vec!["one", "two"]);
}
#[tokio::test]
async fn retry_after_lost_ack_converges_memory_and_disk_to_authoritative_item() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let storage = std::sync::Arc::new(adapter.clone());
    let actor_info = info.clone();
    tokio::spawn(async move {
        let mut drop_first_ack = true;
        while let Some(
            crate::session::persistence::PersistenceMsg::AppendCwdSwitchAndAck {
                item,
                respond_to,
            },
        ) = rx.recv().await
        {
            let result = storage
                .append_cwd_switch_commit_aware(&actor_info, &item)
                .await
                .map_err(|error| match error {
                    crate::session::storage::AppendCwdSwitchError::NotCommitted(
                        error,
                    ) => fuigo_chat_state::StrictAppendError::NotCommitted(error),
                    crate::session::storage::AppendCwdSwitchError::Committed {
                        acknowledgement,
                        source,
                    } => {
                        fuigo_chat_state::StrictAppendError::Committed {
                            acknowledgement,
                            source,
                        }
                    }
                });
            if drop_first_ack {
                drop_first_ack = false;
            } else {
                let _ = respond_to.send(result);
            }
        }
    });
    let persistence = crate::session::chat_persistence::ChannelChatPersistence::new(tx);
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    let chat = fuigo_chat_state::ChatStateActor::spawn(
        vec![],
        fuigo_sampling_types::SamplingConfig {
            base_url: String::new(),
            model: String::new(),
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            max_retries: None,
            api_backend: Default::default(),
            extra_headers: Default::default(),
            query_params: Default::default(),
            env_http_headers: Default::default(),
            context_window: std::num::NonZeroU64::new(128_000).unwrap(),
            max_request_bytes: None,
            reasoning_effort: None,
            stream_tool_calls: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        Box::new(persistence),
        event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    assert!(matches!(
            chat.append_working_directory_switch_and_ack(
                "authoritative A".into(),
                std::num::NonZeroU64::new(5).unwrap(),
            )
            .await,
            Err(fuigo_chat_state::StrictAppendError::Indeterminate(_))
        ));
    assert!(chat.get_conversation().await.is_empty());
    assert!(matches!(
            chat.append_working_directory_switch_and_ack(
                "candidate B".into(),
                std::num::NonZeroU64::new(5).unwrap(),
            )
            .await
            .unwrap(),
            fuigo_chat_state::StrictAppendAck::AlreadyPresent(item)
                if item.text_content() == "authoritative A"
        ));
    let memory = chat.get_conversation().await;
    let disk = adapter
        .read_chat_history_sync(adapter.chat_file(&info), CHAT_FORMAT_VERSION)
        .unwrap();
    assert_eq!(memory.len(), 1);
    assert_eq!(disk.len(), 1);
    assert_eq!(memory[0].text_content(), "authoritative A");
    assert_eq!(disk[0].text_content(), "authoritative A");
}
#[tokio::test]
async fn acknowledged_chat_append_preserves_existing_file_bytes_and_appends_once() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let first = ConversationItem::system("sys");
    let second = ConversationItem::assistant("answer");
    adapter.append_chat_message(&info, &first).await.unwrap();
    adapter.append_chat_message(&info, &second).await.unwrap();
    let path = adapter.chat_file(&info);
    let prefix = std::fs::read(&path).unwrap();
    let switch = ConversationItem::working_directory_switch("moved", 4);
    assert!(matches!(
            adapter
                .append_cwd_switch_commit_aware(&info, &switch)
                .await
                .unwrap(),
            fuigo_chat_state::StrictAppendAck::Appended
        ));
    let after = std::fs::read(&path).unwrap();
    assert!(after.starts_with(&prefix));
    let mut expected_suffix = serde_json::to_vec(&switch).unwrap();
    expected_suffix.push(b'\n');
    assert_eq!(&after[prefix.len()..], expected_suffix);
    let loaded = adapter.read_chat_history_sync(path, CHAT_FORMAT_VERSION).unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(loaded[2].working_directory_switch_generation(), Some(4));
}
/// Same self-healing for `updates.jsonl` appends, and the lenient reader skips the isolated torn line.
#[tokio::test]
async fn append_update_terminates_torn_trailing_line() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let notification = |text: &str| SessionUpdate::Acp(
        Box::new(
            acp::SessionNotification::new(
                info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(
                    acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(text.to_string())),
                    ),
                ),
            ),
        ),
    );
    adapter.append_update(&info, &notification("first")).await.unwrap();
    let updates_path = adapter.updates_file(&info);
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&updates_path)
            .unwrap();
        f.write_all(br#"{"timestamp":"2026-07-06T00:00:00Z","update":{"sessionId":"tor"#)
            .unwrap();
    }
    adapter.append_update(&info, &notification("second")).await.unwrap();
    let raw = std::fs::read_to_string(&updates_path).unwrap();
    assert_eq!(
            raw.lines().count(),
            3,
            "first + torn(terminated) + second: {raw:?}"
        );
    let updates = adapter.read_updates_jsonl(updates_path).unwrap();
    assert_eq!(updates.len(), 2, "torn line skipped, real updates kept");
}
/// End-to-end resume-path regression for the incident: a live session with a merged record in `chat_history.jsonl` must still load.
/// (Merged record: crash mid-append, then log-and-continue appended the next record onto the partial line.)
/// Previously `load_session_without_updates` returned InvalidData ("expected `,` or `}` at line 1 column N").
/// That surfaced to the user as "Couldn't load session: … FS_OTHER" and permanently bricked the session.
#[tokio::test]
async fn load_session_without_updates_survives_merged_chat_line() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter
        .append_chat_message(&info, &ConversationItem::user("real turn"))
        .await
        .unwrap();
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(adapter.chat_file(&info))
            .unwrap();
        f.write_all(
                br#"{"type":"assistant","content":"cut mid{"type":"user","content":[{"type":"text","text":"merged"}]}"#,
            )
            .unwrap();
        f.write_all(b"\n").unwrap();
    }
    let loaded = adapter.load_session_without_updates(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(
            user_text(&loaded.chat_history),
            vec!["real turn"],
            "resume succeeds; only the merged record is dropped"
        );
}
#[cfg(unix)]
use crate::test_support::{set_unix_mode, unix_mode};
#[tokio::test]
#[cfg(unix)]
async fn init_session_creates_owner_only_session_and_parent_dirs() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let session_dir = temp_dir
        .path()
        .join("sessions")
        .join(crate::util::fuigo_home::encode_cwd_dirname(&info.cwd))
        .join(info.id.to_string());
    assert_eq!(unix_mode(&session_dir), 0o700, "session dir must be 0700");
    assert_eq!(
            unix_mode(session_dir.parent().unwrap()),
            0o700,
            "<encoded-cwd> parent must be 0700"
        );
    assert_eq!(
            unix_mode(&temp_dir.path().join("sessions")),
            0o700,
            "sessions root must be 0700"
        );
}
/// Dirs loosened on disk (e.g. by an older fuigo) re-tighten on next touch.
#[tokio::test]
#[cfg(unix)]
async fn init_session_retightens_loosened_existing_dirs() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let session_dir = temp_dir
        .path()
        .join("sessions")
        .join(crate::util::fuigo_home::encode_cwd_dirname(&info.cwd))
        .join(info.id.to_string());
    set_unix_mode(&session_dir, 0o755);
    set_unix_mode(session_dir.parent().unwrap(), 0o755);
    adapter.init_session(&info, default_model_id()).await.unwrap();
    assert_eq!(unix_mode(&session_dir), 0o700);
    assert_eq!(unix_mode(session_dir.parent().unwrap()), 0o700);
}
#[tokio::test]
#[cfg(unix)]
async fn copy_session_data_creates_owner_only_target_dir() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let source = create_test_info();
    adapter.init_session(&source, default_model_id()).await.unwrap();
    let target = Info {
        id: acp::SessionId::new("forked-session-456"),
        cwd: source.cwd.clone(),
    };
    adapter
        .copy_session_data(&source, &target, CopySessionOptions::default())
        .await
        .unwrap();
    let target_dir = temp_dir
        .path()
        .join("sessions")
        .join(crate::util::fuigo_home::encode_cwd_dirname(&target.cwd))
        .join(target.id.to_string());
    assert_eq!(unix_mode(&target_dir), 0o700);
}
/// Explicit-mode parents are caller-owned (temp roots in tests): never chmod'd.
#[tokio::test]
#[cfg(unix)]
async fn explicit_session_dir_does_not_tighten_parent() {
    let temp_dir = TempDir::new().unwrap();
    let parent = temp_dir.path().join("caller-owned");
    std::fs::create_dir(&parent).unwrap();
    set_unix_mode(&parent, 0o755);
    let child = parent.join("child-session");
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(child.clone());
    adapter.init_session(&create_test_info(), default_model_id()).await.unwrap();
    assert_eq!(unix_mode(&child), 0o700, "explicit dir must be tightened");
    assert_eq!(
            unix_mode(&parent),
            0o755,
            "caller-owned parent must not be chmod'd in Explicit mode"
        );
}
#[tokio::test]
async fn usage_json_rewrites_session_and_appends_turns() {
    use crate::session::usage_file::{SessionUsageFile, UsageSummary};
    use fuigo_chat_state::UsageLedger;
    use fuigo_sampling_types::TokenUsage;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let tu = |prompt, completion| TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
    };
    let mut ledger = UsageLedger::default();
    ledger.record_main_loop_call("grok-4", &tu(100, 20), Some(10), Some(50));
    let mut file = SessionUsageFile::new(info.id.to_string());
    let first = UsageSummary::from_ledger(&ledger);
    file.apply_turn(1, "t1", &first, None);
    adapter.write_usage(&info, &file).await.unwrap();
    ledger.record_main_loop_call("grok-4", &tu(40, 10), Some(10), Some(20));
    let mut loaded = adapter.read_usage(&info).await.unwrap().unwrap();
    loaded.apply_turn(2, "t2", &UsageSummary::from_ledger(&ledger), Some(&first));
    adapter.write_usage(&info, &loaded).await.unwrap();
    let persisted = adapter.read_usage(&info).await.unwrap().unwrap();
    assert_eq!(persisted.turns.len(), 2);
    assert_eq!(persisted.turns[0].usage.input_tokens, 100);
    assert_eq!(persisted.turns[1].usage.input_tokens, 40);
    assert_eq!(persisted.session.input_tokens, 140);
    assert_eq!(persisted.session.turn_count, 2);
    let raw = std::fs::read_to_string(adapter.session_dir(&info).join("usage.json"))
        .unwrap();
    assert!(raw.contains("\"turns\""));
    assert!(raw.contains("\"session\""));
}
/// Two processes appending turns to one session (a leader and an attached client, a resume racing a live session)
/// each read `usage.json`, add their turn and write it back. Without a lock across that read-modify-write the later
/// write replaces the earlier one's turn.
#[tokio::test]
async fn two_writers_updating_usage_keep_every_turn() {
    use crate::session::usage_file::UsageSummary;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let first = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let second = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    first.init_session(&info, default_model_id()).await.unwrap();
    const PER_WRITER: u32 = 25;
    async fn write_turns(adapter: JsonlStorageAdapter, info: Info, base: u32) {
        for i in 0..PER_WRITER {
            let turn = base + i;
            let live = UsageSummary {
                input_tokens: 1,
                model_calls: 1,
                ..UsageSummary::default()
            };
            adapter
                .update_usage(
                    &info,
                    None,
                    Box::new(move |file| {
                        let mut file = file.unwrap_or_default();
                        file.apply_turn(turn, "t", &live, None);
                        file
                    }),
                )
                .await
                .unwrap();
        }
    }
    tokio::join!(
        write_turns(first.clone(), info.clone(), 100),
        write_turns(second.clone(), info.clone(), 200),
    );
    let persisted = first.read_usage(&info).await.unwrap().unwrap();
    assert_eq!(persisted.turns.len(), 2 * PER_WRITER as usize, "no turn may be lost");
    assert_eq!(persisted.session.input_tokens, 2 * u64::from(PER_WRITER));
}
#[tokio::test]
async fn corrupt_usage_json_does_not_read_as_missing() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.session_dir(&info).join("usage.json");
    std::fs::write(&path, "{not-json").unwrap();
    let err = adapter.read_usage(&info).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not-json");
}
/// P114 (Fable P111 #1): `rewind_points.jsonl` holding a torn row (a record cut short, inside a multi-byte character, and
/// terminated by the next append). After a rewind that did not need it succeeds, the persistence actor truncates the
/// file from the target; a ConversationOnly rewind merges it. Both read the file strictly, so the torn row made them
/// fail and left the undone prompts' points on disk, where the next resume loads them again. They must succeed, drop or
/// fold exactly the readable rows they were asked to, and keep the damaged row (it records which prompts' saved files
/// are missing).
#[tokio::test]
async fn rewind_point_truncate_and_merge_keep_a_torn_row_and_succeed() {
    use fuigo_paths::RelPathBuf;
    use fuigo_workspace::session::file_state::{FileSnapshot, RewindPoint};
    let point = |idx: usize, file: &str, content: &str| {
        let mut p = RewindPoint::new(idx);
        p.add_snapshot(FileSnapshot::new(RelPathBuf::new(file).unwrap(), Some(content.to_string())));
        serde_json::to_vec(&p).unwrap()
    };
    let full = point(2, "d.rs", "café");
    let accent = full.windows(2).position(|w| w == "é".as_bytes()).unwrap();
    let torn = full[..accent + 1].to_vec();
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let mut body = Vec::new();
    for row in [point(1, "a.rs", "a1"), torn.clone(), point(3, "b.rs", "b3"), point(4, "c.rs", "c4")] {
        body.extend_from_slice(&row);
        body.push(b'\n');
    }
    std::fs::write(&path, &body).unwrap();
    let rows = |path: &std::path::Path| -> Vec<Result<usize, Vec<u8>>> {
        std::fs::read(path)
            .unwrap()
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice::<RewindPoint>(line).map(|p| p.prompt_index).map_err(|_| line.to_vec()))
            .collect()
    };

    adapter.truncate_rewind_points_from(&info, 4).await.expect("truncating past the torn row works");
    assert_eq!(rows(&path), vec![Ok(1), Err(torn.clone()), Ok(3)], "only the point of prompt 4 is dropped");

    adapter.merge_rewind_points_from(&info, 2).await.expect("merging works");
    let merged = rows(&path);
    assert_eq!(merged, vec![Ok(1), Err(torn.clone())], "prompt 3 folds into prompt 1; the torn row is kept, last");
    let first: RewindPoint = serde_json::from_slice(std::fs::read(&path).unwrap().split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(first.file_snapshots.len(), 2, "prompt 1's point now also holds prompt 3's saved file");
}

/// Every regular file under `dir` with its Unix mode bits.
#[cfg(unix)]
fn p120_modes(dir: &std::path::Path) -> Vec<(std::path::PathBuf, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            out.extend(p120_modes(&path));
        } else if meta.is_file() {
            out.push((path, meta.permissions().mode() & 0o777));
        }
    }
    out
}
/// P120 (R113 R3.5): session files are created readable by the owner only, whatever the umask.
#[cfg(unix)]
#[tokio::test]
async fn p120_session_files_are_created_owner_only() {
    // SAFETY: umask only changes the process's default creation mask.
    unsafe { libc::umask(0o022) };
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::user("hello")).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(create_test_notification())))
        .await
        .unwrap();
    adapter.write_plan_state(&info, &create_test_plan_state()).await.unwrap();
    let seg = crate::extensions::notification::CompactionSegmentFile {
        items: vec![ConversationItem::user("a")],
        summary: "s".to_string(),
        detail: fuigo_chat_state::CompactionDetail::Verbose,
        checkpoint: None,
        timestamp: "2026-01-01T00:00:00Z".to_string(),
    };
    adapter.write_compaction_segment(&info, &seg).await.unwrap();
    let modes = p120_modes(&adapter.session_dir(&info));
    assert!(modes.len() >= 5, "control: the session wrote its files: {modes:?}");
    let loose: Vec<_> = modes.iter().filter(|(_, mode)| *mode != 0o600).collect();
    assert!(loose.is_empty(), "session files with a mode other than 0600: {loose:?}");
}
/// P120: a session file that already exists with a looser mode (an older version, a restored backup) is tightened
/// when it is opened for writing.
#[cfg(unix)]
#[tokio::test]
async fn p120_existing_loose_session_files_are_tightened_on_write() {
    use std::os::unix::fs::PermissionsExt;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::user("hello")).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(create_test_notification())))
        .await
        .unwrap();
    let dir = adapter.session_dir(&info);
    let loosen = || {
        for (path, _) in p120_modes(&dir) {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    };
    loosen();
    adapter.append_chat_message(&info, &ConversationItem::user("again")).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(create_test_notification())))
        .await
        .unwrap();
    let mode = |name: &str| std::fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(crate::session::storage::CHAT_HISTORY_FILE), 0o600, "chat history");
    assert_eq!(mode("updates.jsonl"), 0o600, "updates");
    loosen();
    adapter.update_current_model(&info, &default_model_id()).await.unwrap();
    assert_eq!(mode(crate::session::storage::SUMMARY_FILE), 0o600, "summary");
}
/// P120: a fork copies the source's sidecars and transcripts, and the copies are owner-only even when
/// the source files are loose (an older version wrote them 0644).
#[cfg(unix)]
#[tokio::test]
async fn p120_forked_session_files_are_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let source = Info { id: acp::SessionId::new("src-p120-modes"), cwd: "/src".to_string() };
    adapter.init_session(&source, default_model_id()).await.unwrap();
    adapter.append_chat_message(&source, &ConversationItem::user("hello")).await.unwrap();
    std::fs::write(adapter.plan_file(&source), b"plan").unwrap();
    std::fs::write(adapter.signals_file(&source), b"signals").unwrap();
    std::fs::write(adapter.session_dir(&source).join("tool_state.json"), b"{\"todo\":[]}").unwrap();
    let compaction = adapter.session_dir(&source).join(fuigo_compaction_transcript::COMPACTION_DIR);
    std::fs::create_dir_all(&compaction).unwrap();
    std::fs::write(compaction.join("segment_000.md"), b"# segment").unwrap();
    for (path, _) in p120_modes(&adapter.session_dir(&source)) {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let target = Info { id: acp::SessionId::new("tgt-p120-modes"), cwd: "/tgt".to_string() };
    adapter.copy_session_data(&source, &target, CopySessionOptions::default()).await.unwrap();
    let modes = p120_modes(&adapter.session_dir(&target));
    assert!(modes.len() >= 4, "control: the fork wrote its files: {modes:?}");
    let loose: Vec<_> = modes.iter().filter(|(_, mode)| *mode != 0o600).collect();
    assert!(loose.is_empty(), "forked files with a mode other than 0600: {loose:?}");
}
/// P120: the pre-strip backup of a loose chat file is owner-only.
#[cfg(unix)]
#[tokio::test]
async fn p120_pre_strip_backup_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(tmp.path().to_path_buf());
    let info = create_test_info();
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::user("hello")).await.unwrap();
    let chat = adapter.chat_file(&info);
    std::fs::set_permissions(&chat, std::fs::Permissions::from_mode(0o644)).unwrap();
    adapter.backup_chat_history_before_strip(&info).await.unwrap();
    let backup = chat.with_extension("jsonl.pre-strip");
    assert_eq!(std::fs::metadata(&backup).unwrap().permissions().mode() & 0o777, 0o600);
}
/// A `rewind_points.jsonl` of three rows in file order: prompt 0, a row cut short in the middle of its fields (a crash in
/// the middle of an append, terminated by the next append), prompt 2.
fn p123_rewind_file_with_a_damaged_row() -> Vec<u8> {
    use fuigo_workspace::session::file_state::RewindPoint;
    let mut bytes = Vec::new();
    bytes.extend(serde_json::to_vec(&RewindPoint::new(0)).unwrap());
    bytes.push(b'\n');
    let second = serde_json::to_vec(&RewindPoint::new(1)).unwrap();
    bytes.extend_from_slice(&second[..second.len() / 2]);
    bytes.push(b'\n');
    bytes.extend(serde_json::to_vec(&RewindPoint::new(2)).unwrap());
    bytes.push(b'\n');
    bytes
}

/// P123 (P114 open item 3a): the full load (`load_session`, which export and the writeback backfill use) and
/// `load_rewind_points` read `rewind_points.jsonl` strictly, so one damaged row made them fail. They now tolerate it the way
/// rewind does: the readable rows are returned, the damaged row is left in the file byte for byte, and the load succeeds.
#[tokio::test]
async fn a_damaged_rewind_row_does_not_fail_the_full_load() {
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let original = p123_rewind_file_with_a_damaged_row();
    std::fs::write(&path, &original).unwrap();
    let loaded = adapter
        .load_session(&info, crate::session::storage::Access::Reader)
        .await
        .expect("a damaged rewind row must not fail the full load (export, writeback backfill)");
    let indexes: Vec<usize> = loaded.rewind_points.iter().map(|point| point.prompt_index).collect();
    assert_eq!(indexes, vec![0, 2], "the readable rows are loaded");
    assert_eq!(loaded.damaged_rewind_lines, vec![2], "the damaged row is reported by its line number");
    let points = adapter
        .load_rewind_points(&info)
        .await
        .expect("a damaged rewind row must not fail load_rewind_points");
    assert_eq!(points.len(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), original, "loading never changes the file: the damaged row is kept");
}

/// P123 (P114 open item 3b): a truncate or merge of `rewind_points.jsonl` read the file, then renamed a rewritten copy
/// over it, and an append another process made in between was lost. The rewrite now holds the append lock from its read to
/// its rename, so the append waits and lands after the rename. The rewrite is held between its read and its write here:
/// the test checks the append lock is held at that point (no timing involved), then lets a second writer append meanwhile.
#[tokio::test]
async fn a_rewind_points_rewrite_does_not_lose_an_append_made_during_it() {
    use fuigo_workspace::session::file_state::RewindPoint;
    for merge in [false, true] {
        let temp_dir = TempDir::new().unwrap();
        let info = create_test_info();
        let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
        adapter.init_session(&info, default_model_id()).await.unwrap();
        for i in 0..3 {
            adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
        }
        let path = adapter.rewind_points_file_path(&info).unwrap();
        let (held, release) = super::load_repair::seams::hold_next_write(&path);
        let rewriter = adapter.clone();
        let rewrite_info = info.clone();
        let rewrite = tokio::spawn(async move {
            if merge {
                rewriter.merge_rewind_points_from(&rewrite_info, 2).await
            } else {
                rewriter.truncate_rewind_points_from(&rewrite_info, 2).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(20), held)
            .await
            .expect("the rewrite reached its write")
            .unwrap();
        // The rewrite has read the file and waits to write. Nobody else may append now: it holds the append lock.
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("jsonl.lock"))
            .unwrap();
        assert!(
            fs2::FileExt::try_lock_exclusive(&probe).is_err(),
            "merge={merge}: the rewrite does not hold the append lock between its read and its rename"
        );
        // Another writer appends prompt 5 meanwhile: it waits for the lock and lands after the rename.
        let appender = adapter.clone();
        let append_info = info.clone();
        let append = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(appender.append_rewind_point(&append_info, &RewindPoint::new(5)))
        });
        release.send(()).unwrap();
        rewrite.await.unwrap().unwrap();
        append.join().unwrap().unwrap();
        let indexes: Vec<usize> = adapter
            .load_rewind_points(&info)
            .await
            .unwrap()
            .iter()
            .map(|point| point.prompt_index)
            .collect();
        assert!(
            indexes.contains(&5),
            "merge={merge}: the append made during the rewrite was lost; rows now: {indexes:?}"
        );
        assert!(indexes.contains(&0) && indexes.contains(&1), "merge={merge}: the kept rows are there: {indexes:?}");
        assert!(!indexes.contains(&2), "merge={merge}: the rewrite still did its work: {indexes:?}");
    }
}

/// P123: the rewrite runs on the persistence actor's queue, so an append lock held for good by another
/// process (suspended inside its append) must not hold every later write and flush hostage. The rewrite waits a bounded
/// time and then fails with `WouldBlock`, leaving the file as it was.
#[tokio::test]
#[serial_test::serial(rewrite_lock_wait)]
async fn a_rewind_points_rewrite_gives_up_when_the_append_lock_stays_held() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let before = std::fs::read(&path).unwrap();
    let held = JsonlStorageAdapter::lock_append_by_path(&path).unwrap();
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(200, std::sync::atomic::Ordering::Relaxed);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), adapter.truncate_rewind_points_from(&info, 1)).await;
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(0, std::sync::atomic::Ordering::Relaxed);
    drop(held);
    let error = outcome
        .expect("the rewrite must not wait for a held lock for ever")
        .expect_err("a lock that stays held fails the rewrite");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "a failed rewrite leaves the file as it was");
    adapter.truncate_rewind_points_from(&info, 1).await.expect("the rewrite works once the lock is free");
}

/// P123: a lock file that cannot be opened at all (here a directory sits where it belongs) must not make
/// a rewrite that worked before fail: it goes ahead without the lock, as the readers do.
#[tokio::test]
async fn a_rewind_points_rewrite_does_not_need_a_usable_lock_file() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let _ = std::fs::remove_file(path.with_extension("jsonl.lock"));
    std::fs::create_dir(path.with_extension("jsonl.lock")).unwrap();
    adapter
        .truncate_rewind_points_from(&info, 1)
        .await
        .expect("an unusable lock file does not fail the rewrite");
    let rows = std::fs::read_to_string(&path).unwrap();
    assert_eq!(rows.lines().count(), 1, "the rewrite was made: {rows}");
}

/// P123: a process that only READS the rewind points holds the append lock shared. The rewrite holds it
/// shared too (which still keeps every append, an exclusive taker, out), so a reader that is suspended does not make it
/// fail.
#[tokio::test]
#[serial_test::serial(rewrite_lock_wait)]
async fn a_rewind_points_rewrite_does_not_wait_for_a_reader() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let reader = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(path.with_extension("jsonl.lock")).unwrap();
    fs2::FileExt::lock_shared(&reader).unwrap();
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(300, std::sync::atomic::Ordering::Relaxed);
    let outcome = adapter.truncate_rewind_points_from(&info, 1).await;
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(0, std::sync::atomic::Ordering::Relaxed);
    drop(reader);
    outcome.expect("a reader holding the lock shared does not stop the rewrite");
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
}

/// P140 (K19): two rewriters of `rewind_points.jsonl` (two Fuigo processes; here two adapters on their own threads, each
/// with its own lock handles) both held the append lock SHARED, so both read, edited and renamed and the later rename
/// dropped the earlier edit. Rewriter A is held between its read and its rename; rewriter B, whose edit is the larger,
/// must wait for A (it cannot finish while A is held) and then apply its edit on top of A's.
#[tokio::test]
#[serial_test::serial(rewrite_lock_wait)]
async fn two_rewind_points_rewriters_do_not_lose_each_others_edit() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..6 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let (held, release) = super::load_repair::seams::hold_next_write(&path);
    let a = adapter.clone();
    let a_info = info.clone();
    let rewrite_a = tokio::spawn(async move { a.truncate_rewind_points_from(&a_info, 4).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), held)
        .await
        .expect("rewriter A reached its write")
        .unwrap();
    // A has read the six rows and waits to rename. B, in "another process", drops rows 2 and later.
    let b = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let b_info = info.clone();
    let contended_before = super::REWRITE_LOCK_CONTENDED.load(std::sync::atomic::Ordering::SeqCst);
    let mut rewrite_b = tokio::spawn(async move { b.truncate_rewind_points_from(&b_info, 2).await });
    // B must be seen queued behind A (it found the rewrite lock held), and must still be waiting afterwards.
    let queued = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while super::REWRITE_LOCK_CONTENDED.load(std::sync::atomic::Ordering::SeqCst) == contended_before {
        assert!(!rewrite_b.is_finished(), "rewriter B finished while rewriter A was still between its read and its rename");
        assert!(std::time::Instant::now() < queued, "rewriter B never queued behind rewriter A");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!rewrite_b.is_finished(), "rewriter B finished while rewriter A was still between its read and its rename");
    release.send(()).unwrap();
    rewrite_a.await.unwrap().unwrap();
    rewrite_b.await.unwrap().unwrap();
    let indexes: Vec<usize> = adapter
        .load_rewind_points(&info)
        .await
        .unwrap()
        .iter()
        .map(|point| point.prompt_index)
        .collect();
    assert_eq!(indexes, vec![0, 1], "one rewriter's edit was lost");
}

/// P140: a rewrite lock that stays held (another process suspended inside its rewrite) fails the rewrite after the same
/// bounded wait as the append lock, with `WouldBlock`, and leaves the file as it was. The lock file is owner-only.
#[tokio::test]
#[serial_test::serial(rewrite_lock_wait)]
async fn a_rewind_points_rewrite_gives_up_when_the_rewrite_lock_stays_held() {
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let before = std::fs::read(&path).unwrap();
    let lock_path = path.with_extension("jsonl.rewrite.lock");
    let held = super::super::owner_only::open(
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false),
        &lock_path,
    )
    .unwrap();
    fs2::FileExt::lock_exclusive(&held).unwrap();
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(200, std::sync::atomic::Ordering::Relaxed);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), adapter.merge_rewind_points_from(&info, 1)).await;
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(0, std::sync::atomic::Ordering::Relaxed);
    drop(held);
    let error = outcome
        .expect("the rewrite must not wait for a held rewrite lock for ever")
        .expect_err("a rewrite lock that stays held fails the rewrite");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock, "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "a failed rewrite leaves the file as it was");
    adapter.merge_rewind_points_from(&info, 1).await.expect("the rewrite works once the lock is free");
}

/// P146: a rewind takes the rewrite lock before it changes anything and hands it to its own rewrite, which gives it
/// back. Taken, it keeps a second rewriter (another process) out until the rewind is done, and the rewind's own rewrite
/// and put-back do not wait for the lock it already holds. Held by another process past the wait, taking it fails with `WouldBlock`.
#[tokio::test]
#[serial_test::serial(rewrite_lock_wait)]
async fn a_rewind_holds_the_rewrite_lock_from_before_it_starts_until_it_is_done() {
    use crate::session::storage::RewindPointsRewrite;
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..4 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(300, std::sync::atomic::Ordering::Relaxed);

    let lock = adapter.lock_rewind_points_rewrite(&info).await.expect("the lock is free");
    assert!(lock.rewrite.is_some(), "the lock file was opened and locked");
    // Another process's rewriter (its own handle on the lock file) cannot get in while the rewind holds it.
    let other = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let blocked = other.truncate_rewind_points_from(&info, 1).await.expect_err("the rewind holds the lock");
    assert_eq!(blocked.kind(), std::io::ErrorKind::WouldBlock, "{blocked}");
    let blocked = other.lock_rewind_points_rewrite(&info).await.expect_err("the rewind holds the lock");
    assert_eq!(blocked.kind(), std::io::ErrorKind::WouldBlock, "{blocked}");
    // The rewind's own rewrite runs while it holds the lock (it does not wait for it); the lock is still held after.
    let before = std::fs::read(&path).unwrap();
    let undo = adapter
        .rewrite_rewind_points_holding(&info, RewindPointsRewrite::TruncateFrom(2), vec![], None)
        .await
        .expect("the rewind's rewrite runs under its own lock");
    assert_eq!(undo.previous.as_deref(), Some(&before[..]), "what the file held before is kept");
    assert_eq!(undo.written, std::fs::read(&path).unwrap(), "what was written is kept");
    let blocked = other.lock_rewind_points_rewrite(&info).await.expect_err("still held after the rewrite");
    assert_eq!(blocked.kind(), std::io::ErrorKind::WouldBlock, "{blocked}");
    let indexes: Vec<usize> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<RewindPoint>(l).unwrap().prompt_index)
        .collect();
    assert_eq!(indexes, vec![0, 1]);
    // While the rewind runs, its previous content has a durable copy. Another process appends meanwhile.
    let copy = path.with_extension("jsonl.pre-rewind");
    assert_eq!(std::fs::read(&copy).unwrap(), before, "the durable copy holds what the file held");
    other.append_rewind_point(&info, &RewindPoint::new(9)).await.expect("appends still land");
    // The rewind did not go through: the file is put back with the appended row kept, the copy goes, then the lock
    // is released.
    adapter.end_rewind_points_rewrite(&info, undo, true).await.expect("put back");
    drop(lock);
    let indexes: Vec<usize> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<RewindPoint>(l).unwrap().prompt_index)
        .collect();
    assert_eq!(indexes, vec![0, 1, 2, 3, 9], "what the file held, then the row appended since");
    assert!(std::fs::read(&path).unwrap().starts_with(&before));
    assert!(!copy.exists(), "the durable copy is removed once the rewind is done");
    let after = other.lock_rewind_points_rewrite(&info).await.expect("released once the rewind is done");
    drop(after);
    let undo = adapter
        .rewrite_rewind_points_holding(&info, RewindPointsRewrite::MergeFrom(1), vec![], None)
        .await
        .expect("the rewrite works once the lock is free");
    adapter.end_rewind_points_rewrite(&info, undo, false).await.expect("done");
    assert!(!copy.exists(), "a rewind that went through leaves no copy");
    super::REWRITE_LOCK_WAIT_OVERRIDE_MS.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// P146: a put-back after a failed rewind keeps a row appended since on its own line, even when the
/// file's last row had no newline (the reader accepts such a row): the two rows must not run into one damaged line.
#[tokio::test]
async fn a_put_back_does_not_join_an_unterminated_last_row_and_an_appended_row() {
    use crate::session::storage::RewindPointsRewrite;
    use fuigo_workspace::session::file_state::RewindPoint;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    for i in 0..3 {
        adapter.append_rewind_point(&info, &RewindPoint::new(i)).await.unwrap();
    }
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let mut unterminated = std::fs::read(&path).unwrap();
    assert_eq!(unterminated.pop(), Some(b'\n'));
    std::fs::write(&path, &unterminated).unwrap();
    let lock = adapter.lock_rewind_points_rewrite(&info).await.unwrap();
    let undo = adapter.rewrite_rewind_points_holding(&info, RewindPointsRewrite::TruncateFrom(1), vec![], None).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(7)).await.unwrap();
    adapter.end_rewind_points_rewrite(&info, undo, true).await.expect("put back");
    drop(lock);
    let indexes: Vec<usize> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<RewindPoint>(l).expect("every row parses").prompt_index)
        .collect();
    assert_eq!(indexes, vec![0, 1, 2, 7]);
    assert!(!path.with_extension("jsonl.pre-rewind").exists());
}

/// P140: the rewrite lock file is created by the rewrite itself, owner-only (the P120 rule).
#[cfg(unix)]
#[tokio::test]
async fn the_rewind_points_rewrite_lock_file_is_created_owner_only() {
    use fuigo_workspace::session::file_state::RewindPoint;
    use std::os::unix::fs::PermissionsExt as _;
    let temp_dir = TempDir::new().unwrap();
    let info = create_test_info();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter.append_rewind_point(&info, &RewindPoint::new(0)).await.unwrap();
    let path = adapter.rewind_points_file_path(&info).unwrap();
    let lock_path = path.with_extension("jsonl.rewrite.lock");
    assert!(!lock_path.exists(), "fixture: nothing has rewritten yet");
    adapter.truncate_rewind_points_from(&info, 0).await.unwrap();
    let mode = std::fs::metadata(&lock_path).expect("the rewrite made its lock file").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the rewrite lock file is owner-only");
}

// ---- F5-C (design §9.2): the cold load's own writer repairs; an unowned reader of a live session reads only ----

/// A session with one agent message in `updates.jsonl`, and the folder's writer claimed as a cold load claims it.
async fn f5c_seed(root: &std::path::Path, id: &str) -> (JsonlStorageAdapter, Info, fuigo_session_writer::SessionWriter) {
    let adapter = JsonlStorageAdapter::with_root(root.to_path_buf());
    let info = Info { id: acp::SessionId::new(id), cwd: "/work".to_string() };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    adapter
        .append_update(&info, &SessionUpdate::Acp(Box::new(create_test_notification())))
        .await
        .unwrap();
    let writer = fuigo_session_writer::SessionWriter::try_claim(id, adapter.session_dir(&info)).unwrap();
    (adapter, info, writer)
}

/// CT-B1: a cold load of a session whose `chat_history.jsonl` is missing (intact `updates.jsonl`) rebuilds the history
/// as its own writer. Round-1 HIGH B: under rev 1's "try_claim or skip" the load, which holds the slot itself, saw
/// `Busy` and never wrote the rebuild. Fails with the cold load's access resolved as a reader's.
#[tokio::test]
async fn f5c_ct_b1_cold_load_rebuilds_a_missing_history_as_its_own_writer() {
    let root = TempDir::new().unwrap();
    let (adapter, info, writer) = f5c_seed(root.path(), "f5c-ct-b1").await;
    let chat = adapter.chat_file(&info);
    let _ = std::fs::remove_file(&chat);
    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Owner(&writer))
        .await
        .unwrap();
    assert!(!loaded.chat_history.is_empty(), "the cold load returned no history: its rebuild was suppressed");
    assert!(std::fs::metadata(&chat).map(|m| m.len() > 0).unwrap_or(false), "the rebuild was not written");
}

/// CT-B2: the same with an empty history file.
#[tokio::test]
async fn f5c_ct_b2_cold_load_rebuilds_an_empty_history_as_its_own_writer() {
    let root = TempDir::new().unwrap();
    let (adapter, info, writer) = f5c_seed(root.path(), "f5c-ct-b2").await;
    let chat = adapter.chat_file(&info);
    std::fs::write(&chat, b"").unwrap();
    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Owner(&writer))
        .await
        .unwrap();
    assert!(!loaded.chat_history.is_empty(), "the cold load returned no history: its rebuild was suppressed");
    assert!(std::fs::metadata(&chat).map(|m| m.len() > 0).unwrap_or(false), "the rebuild was not written");
}

/// A load of a session a live writer owns, with no history file yet: the rebuild stays in memory, so the history is
/// complete and the live session's folder is not written.
#[tokio::test]
async fn f5c_resident_load_rebuilds_in_memory_and_writes_nothing() {
    let root = TempDir::new().unwrap();
    let (adapter, info, _live) = f5c_seed(root.path(), "f5c-resident-rebuild").await;
    let chat = adapter.chat_file(&info);
    let _ = std::fs::remove_file(&chat);
    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap();
    assert!(!loaded.chat_history.is_empty(), "the resident load lost the history the transcript holds");
    assert!(!chat.exists(), "the resident load wrote the live session's history");
}

/// CT10 (resident load): a load of a session a live writer owns, reading a history with a torn line, writes no
/// `.corrupt` copy (1.0.40 wrote one by path into the live session's folder). Once the session is free, an unowned
/// reader takes the slot and makes the copy, as 1.0.40 did.
#[tokio::test]
async fn f5c_ct10_resident_load_with_a_torn_line_writes_no_corrupt_copy() {
    let root = TempDir::new().unwrap();
    let (adapter, info, live) = f5c_seed(root.path(), "f5c-ct10-resident").await;
    let chat = adapter.chat_file(&info);
    let good = serde_json::to_string(&ConversationItem::user("hello")).unwrap();
    std::fs::write(&chat, format!("{good}\n{{\"type\":\"user\",\"cont\n{good}\n")).unwrap();
    let quarantine = chat.with_extension("jsonl.corrupt");

    let loaded = adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap();
    assert_eq!(loaded.skipped_chat_lines, 1);
    assert!(!quarantine.exists(), "a resident load wrote into the live session's folder");

    drop(live);
    adapter
        .load_session_without_updates(&info, crate::session::storage::Access::Reader)
        .await
        .unwrap();
    assert!(quarantine.exists(), "an unowned reader of a free session keeps 1.0.40's quarantine copy");
}

/// Audit S12-F5: the turn-completion record is appended durably, and the chat history it describes is flushed with it, so
/// a power loss cannot leave a durable turn end over chat lines that never reached the disk. Plain chat appends stay
/// buffered (nothing is flushed per message).
#[tokio::test]
async fn s12_f5_a_durable_turn_boundary_flushes_the_chat_history() {
    use crate::session::storage::StorageAdapter as _;
    let root = tempfile::tempdir().unwrap();
    let adapter = JsonlStorageAdapter::with_root(root.path().to_path_buf());
    let info = crate::session::info::Info {
        id: agent_client_protocol::SessionId::new("s12-f5"),
        cwd: "/work".to_string(),
    };
    adapter.init_session(&info, crate::session::persistence::default_model_id()).await.unwrap();
    let chat = adapter.chat_file(&info);
    adapter.append_chat_message(&info, &ConversationItem::user("hello")).await.unwrap();
    adapter.append_chat_message(&info, &ConversationItem::assistant("hi there")).await.unwrap();
    assert_eq!(fuigo_session_writer::seams::sync_count(&chat), 0, "chat appends are buffered");
    let update = SessionUpdate::Acp(Box::new(agent_client_protocol::SessionNotification::new(
        agent_client_protocol::SessionId::new("s12-f5"),
        agent_client_protocol::SessionUpdate::UserMessageChunk(agent_client_protocol::ContentChunk::new(
            agent_client_protocol::ContentBlock::Text(agent_client_protocol::TextContent::new("turn done".to_string())),
        )),
    )));
    adapter.append_update_durable_commit_aware(&info, &update).await.unwrap();
    assert_eq!(fuigo_session_writer::seams::sync_count(&chat), 1, "the durable turn boundary flushes the chat file");
}
/// Audit 1.0.47 F2: the per-record `summary.json` counters land once per turn boundary, not once per record. Before the
/// fix each of a turn's 7 records below rewrote the summary (2 fsyncs each); now the durable update writes it once.
#[cfg(unix)]
#[tokio::test]
async fn summary_counters_are_written_once_per_turn_boundary() {
    use std::os::unix::fs::MetadataExt;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info { id: acp::SessionId::new("f2-summary-batch"), cwd: "/test/f2".to_string() };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let path = adapter.summary_file(&info);
    let stamp = || (std::fs::metadata(&path).unwrap().ino(), std::fs::read(&path).unwrap());
    let on_disk = || serde_json::from_slice::<Summary>(&std::fs::read(&path).unwrap()).unwrap();
    let update = || SessionUpdate::Acp(Box::new(create_test_notification()));
    // Records up to the first update still write through: a crash in turn 1 never leaves an unused-looking husk, even
    // when the turn's chat line comes first (review M2: it used to spend the write-through and leave num_messages 0).
    adapter.append_chat_message(&info, &ConversationItem::user("q")).await.unwrap();
    assert_eq!(on_disk().num_chat_messages, 1);
    adapter.append_update(&info, &update()).await.unwrap();
    assert_eq!(on_disk().num_messages, 1, "the first update is on disk: the session is not hidden as unused");
    let mut writes = 0;
    let mut last = stamp();
    let mut note = |writes: &mut usize| {
        let now = stamp();
        if now != last {
            *writes += 1;
            last = now;
        }
    };
    for turn in 0..3usize {
        for i in 0..2 {
            adapter.append_chat_message(&info, &ConversationItem::user(format!("t{turn}-{i}"))).await.unwrap();
            note(&mut writes);
        }
        for _ in 0..5 {
            adapter.append_update(&info, &update()).await.unwrap();
            note(&mut writes);
        }
        // Mid-turn the file is one turn behind; a read in this process sees the held counts.
        assert_eq!(on_disk().num_messages, 1 + 6 * turn);
        let live = adapter.read_summary_sync(&info).unwrap();
        assert_eq!((live.num_messages, live.num_chat_messages), (1 + 6 * turn + 5, 1 + 2 * (turn + 1)));
        adapter.append_update_durable_commit_aware(&info, &update()).await.map_err(|e| e.into_io_error()).unwrap();
        note(&mut writes);
        let summary = on_disk();
        assert_eq!((summary.num_messages, summary.num_chat_messages), (1 + 6 * (turn + 1), 1 + 2 * (turn + 1)));
    }
    assert_eq!(writes, 3, "one summary write per turn (was 21: one per record)");

    // A barrier (FlushAndAck, release) writes held counts without waiting for a boundary.
    adapter.append_update(&info, &update()).await.unwrap();
    assert_eq!(on_disk().num_messages, 19);
    adapter.flush_summary(&info).await.unwrap();
    assert_eq!(on_disk().num_messages, 20);

    // A crash mid-turn loses only the held counts: the summary is a turn behind and the session loads.
    adapter.append_chat_message(&info, &ConversationItem::user("lost")).await.unwrap();
    adapter.append_update(&info, &update()).await.unwrap();
    super::summary_defer::forget(&adapter.session_dir(&info));
    let reopened = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let loaded = reopened.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!((loaded.summary.num_messages, loaded.summary.num_chat_messages), (20, 7));
    assert_eq!(loaded.chat_history.len(), 8, "every appended chat line is still there");
}
/// Audit 1.0.47 F7: new-session setup wrote the same history twice per step (the sync write, then the chat-state actor's
/// persist of the same items). A rewrite with the bytes the file already holds is skipped; a changed history is written.
#[cfg(unix)]
#[tokio::test]
async fn rewriting_chat_history_with_the_same_items_is_skipped() {
    use std::os::unix::fs::MetadataExt;
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = Info { id: acp::SessionId::new("f7-same-history"), cwd: "/test/f7".to_string() };
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let chat = adapter.chat_file(&info);
    let ino = || std::fs::metadata(&chat).unwrap().ino();
    let w = adapter.owner(&info).unwrap();
    let setup = vec![ConversationItem::system("sys"), ConversationItem::user("reminder")];
    // `persist_chat_history_jsonl_sync`'s write, then the actor's `replace_chat_history` of the same items.
    super::super::write_bytes_atomic_as(&w, &chat, &super::super::to_jsonl_bytes(&setup).unwrap()).unwrap();
    let first = ino();
    // A skip still flushes the file, so lines that reached it by buffered appends are durable as a replace left them.
    let synced = || fuigo_session_writer::seams::sync_count(&chat);
    let before = synced();
    adapter.replace_chat_history(&info, &setup).await.unwrap();
    assert_eq!(ino(), first, "the same history is not rewritten");
    assert_eq!(synced(), before + 1, "the skipped reporting rewrite flushes the file");
    super::super::write_bytes_atomic_as(&w, &chat, &super::super::to_jsonl_bytes(&setup).unwrap()).unwrap();
    assert_eq!(ino(), first, "nor by the sync writer");
    assert_eq!(synced(), before + 2, "the skipped sync rewrite flushes the file");
    adapter.replace_chat_history_through(&w, &info, &setup).unwrap();
    assert_eq!(ino(), first, "nor by the repair's rewrite through the writer");
    assert_eq!(synced(), before + 3, "the skipped rewrite through the writer flushes the file");
    let changed = vec![ConversationItem::system("sys2"), ConversationItem::user("reminder")];
    adapter.replace_chat_history(&info, &changed).await.unwrap();
    assert_ne!(ino(), first, "a changed history is written");
    let loaded = adapter.load_session(&info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(loaded.chat_history.len(), 2);
}
fn r420_info(id: &str) -> Info {
    Info { id: acp::SessionId::new(id), ..create_test_info() }
}
fn r420_btw_entry(info: &Info, question: &str) -> crate::session::persistence::BtwEntry {
    serde_json::from_value(serde_json::json!({
        "btwSessionId": "btw-1",
        "parentSessionId": info.id,
        "askedAt": "2026-01-01T12:00:00Z",
        "question": question,
        "answer": "the answer",
        "model": "test-model",
        "success": true,
    }))
    .unwrap()
}
/// Whether the session shows in the recent list, the startup scan and the per-directory recent list's predicate.
async fn r420_visible_everywhere(adapter: &JsonlStorageAdapter, info: &Info) -> [bool; 3] {
    let id = info.id.0.as_ref();
    let has = |list: &[crate::session::persistence::Summary]| list.iter().any(|s| s.info.id.0.as_ref() == id);
    let startup = adapter
        .list_sessions_sync(Some(&info.cwd), Some(crate::session::persistence::RecentSessionSelection::Interactive))
        .unwrap()
        .0;
    let loaded = adapter.load_summary(info).await.unwrap();
    [
        has(&adapter.list_sessions_recent(10).await.unwrap()),
        has(&startup),
        !loaded.is_unused_optimistic_husk(),
    ]
}
/// R-420 witness: a session whose only content is a saved side answer is not an unused husk after a restart.
#[tokio::test]
async fn r420_a_saved_side_answer_makes_the_session_visible_after_a_restart() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = r420_info("r420-visible");
    adapter.init_session(&info, default_model_id()).await.unwrap();
    assert_eq!(r420_visible_everywhere(&adapter, &info).await, [false; 3]);
    adapter.append_btw(&info, &r420_btw_entry(&info, "what is the status?")).await.unwrap();
    assert_eq!(r420_visible_everywhere(&adapter, &info).await, [true; 3]);
    let summary = adapter.load_summary(&info).await.unwrap();
    assert_eq!(summary.num_messages, 0, "a side answer is not a message");
    assert_eq!(summary.display_title(), "what is the status?");
    assert!(summary.generated_title.is_none());
    assert_eq!(adapter.read_btw_history(&info, 5).await.unwrap().len(), 1);
}
/// R-420 guards: a manual title is never overwritten, a used session is untouched, a titled one keeps its title.
#[tokio::test]
async fn r420_a_side_summary_never_replaces_a_real_title_or_marks_a_used_session() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let manual = r420_info("r420-manual");
    adapter.init_session(&manual, default_model_id()).await.unwrap();
    adapter.update_session_title(&manual, "Mine".into()).await.unwrap();
    adapter.append_btw(&manual, &r420_btw_entry(&manual, "side")).await.unwrap();
    let kept = adapter.load_summary(&manual).await.unwrap();
    assert_eq!((kept.display_title(), kept.title_is_manual), ("Mine", true));
    // An auto title arriving after a side answer on a manual session is refused too.
    assert!(!adapter.set_generated_title_if_absent(&manual, "Auto".into()).await.unwrap());

    let used = r420_info("r420-used");
    adapter.init_session(&used, default_model_id()).await.unwrap();
    adapter
        .append_update(&used, &SessionUpdate::Acp(Box::new(create_test_notification())))
        .await
        .unwrap();
    assert!(adapter.load_summary(&used).await.unwrap().num_messages > 0);
    adapter.append_btw(&used, &r420_btw_entry(&used, "side")).await.unwrap();
    assert_eq!(adapter.load_summary(&used).await.unwrap().session_summary, "");
}
/// R-420 guard: a failed summary write does not lose the saved answer.
#[tokio::test]
async fn r420_a_failed_summary_write_keeps_the_saved_answer() {
    let temp_dir = TempDir::new().unwrap();
    let adapter = JsonlStorageAdapter::with_root(temp_dir.path().to_path_buf());
    let info = r420_info("r420-failed");
    adapter.init_session(&info, default_model_id()).await.unwrap();
    let summary_path = adapter.btw_history_file(&info).parent().unwrap().join("summary.json");
    std::fs::write(&summary_path, b"{ not json").unwrap();
    adapter.append_btw(&info, &r420_btw_entry(&info, "q")).await.unwrap();
    assert_eq!(std::fs::read(&summary_path).unwrap(), b"{ not json", "the summary write really failed");
    assert_eq!(adapter.read_btw_history(&info, 5).await.unwrap().len(), 1);
}
