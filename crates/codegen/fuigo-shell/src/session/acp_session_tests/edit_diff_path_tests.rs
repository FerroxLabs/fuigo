//! The diff a client approves must name the file the edit tool writes. A client that auto-approves the diff path and holds
//! only writes to that path would otherwise let a write to a differently spelled path (`~`, `..`, a symlink) land unseen.
use super::support::*;
use super::*;
use fuigo_tools::computer::local::{LocalTerminalBackend, MockFs};
use fuigo_tools::registry::types::{SessionContext, ToolConfig, ToolServerConfig};

fn edit_tools() -> Vec<ToolConfig> {
    let mut tools = read_and_edit_toolset();
    tools.push(ToolConfig::from_id("OpenCode:write"));
    tools.push(ToolConfig::from_id("OpenCode:edit"));
    tools
}

/// Runs `call` through `prepare_tool_call` in a session rooted at `cwd`, and returns the diff paths of its start update.
async fn diff_paths(cwd: &std::path::Path, call: ToolCallResponse) -> Vec<String> {
    let (gateway_tx, _gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _persistence_rx) =
        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let (mut actor, mut events) =
        create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.tool_context.cwd = fuigo_paths::AbsPathBuf::new(cwd.to_path_buf()).unwrap();
    *actor.agent.borrow_mut() = test_agent_with_tools(edit_tools()).await;
    let id = call.id.clone();
    let mut deferred = Vec::new();
    let prepared = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        actor.prepare_tool_call(call, &mut deferred),
    )
    .await
    .expect("prepare_tool_call must not hang");
    let mut updates = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Notification(
            crate::session::replay_events::SessionNotification::Acp(n),
        ) = event
        {
            updates.push(serde_json::to_value(&n.update).unwrap());
        }
    }
    let start: Vec<_> = updates
        .iter()
        .filter(|u| u["toolCallId"] == id.as_str() && u["kind"] == "edit")
        .collect();
    assert!(
        !start.is_empty(),
        "no edit start update; prepared ok={}, updates={updates:?}",
        prepared.as_ref().is_ok_and(|r| r.is_ok())
    );
    start
        .into_iter()
        .flat_map(|u| u["content"].as_array().cloned().unwrap_or_default())
        .filter(|c| c["type"] == "diff")
        .map(|c| c["path"].as_str().unwrap().to_owned())
        .collect()
}

/// Runs the real tool with `cwd` over a recording file system, and returns the one path it wrote.
async fn written_path(
    cwd: &std::path::Path,
    fs: Arc<MockFs>,
    tool: &str,
    args: serde_json::Value,
) -> String {
    let ctx = SessionContext {
        backend: Arc::new(LocalTerminalBackend::new()),
        fs: fs.clone(),
        cwd: cwd.to_path_buf(),
        session_folder: cwd.join(".session"),
        session_env: Arc::new(std::collections::HashMap::new()),
        notification_handle: fuigo_tools::notification::ToolNotificationHandle::noop(),
        owner_session_id: None,
        subagent: None,
        parent_scheduler_handle: None,
        skills: vec![],
        session_writer: None,
        state_path: std::path::PathBuf::new(),
        memory_backend: None,
        web_search_config: Default::default(),
        web_fetch_config: Default::default(),
        lsp: None,
        image_gen_config: Default::default(),
        video_gen_config: Default::default(),
        app_builder_deployer_config: Default::default(),
        api_key_provider: None,
        auth_provider: None,
        attribution_callback: None,
        dispatch_gate: None,
        system_reminder_tag: fuigo_tools::reminders::DEFAULT_REMINDER_TAG,
    };
    let config = ToolServerConfig {
        tools: edit_tools(),
        behavior_preset: None,
    };
    let bridge = crate::tools::bridge::ToolBridge::finalize_builder(
        crate::tools::bridge::ToolBridge::get_builder(),
        config,
        ctx,
    )
    .await
    .expect("bridge");
    bridge
        .call(tool, args, "w")
        .await
        .expect("the tool must run");
    // Every case writes "b"; the fixture holds only "a".
    let mut changed = Vec::new();
    for p in fs.list_files().await {
        if fs.get_file(&p).await.as_deref() == Some(b"b".as_slice()) {
            changed.push(p);
        }
    }
    assert_eq!(changed.len(), 1, "exactly one written path: {changed:?}");
    changed[0].to_string_lossy().into_owned()
}

fn call(id: &str, tool: &str, args: &serde_json::Value) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_owned(),
        kind: "function".to_owned(),
        function: crate::sampling::types::ToolCallFunction::new(tool, args.to_string()),
    }
}

/// A workspace with `sub/`, a file `x`, `real.txt` and `link -> real.txt`, mirrored into a recording file system.
async fn workspace() -> (tempfile::TempDir, std::path::PathBuf, Arc<MockFs>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("x"), "a").unwrap();
    std::fs::write(root.join("real.txt"), "a").unwrap();
    // A file whose name differs from "Screen Shot.txt" only by a narrow no-break space (U+202F).
    std::fs::write(root.join("Screen\u{202f}Shot.txt"), "a").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("real.txt"), root.join("link")).unwrap();
    let fs = Arc::new(MockFs::new());
    fs.set_file(root.join("x"), b"a").await;
    fs.set_file(root.join("real.txt"), b"a").await;
    fs.set_file(root.join("sub/../x"), b"a").await;
    fs.set_file(root.join("link"), b"a").await;
    (dir, root, fs)
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn edit_diff_path_is_the_written_path() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let home_name = format!("fuigo-diff-path-{}.txt", uuid::Uuid::new_v4());
            let tilde = format!("~/{home_name}");
            let cases = [
                (
                    "search_replace",
                    serde_json::json!({ "file_path": "sub/../x", "old_string": "a", "new_string": "b" }),
                ),
                (
                    "search_replace",
                    serde_json::json!({ "file_path": "link", "old_string": "a", "new_string": "b" }),
                ),
                (
                    "search_replace",
                    serde_json::json!({ "file_path": tilde, "old_string": "", "new_string": "b" }),
                ),
                (
                    "write",
                    serde_json::json!({ "file_path": tilde, "content": "b" }),
                ),
                (
                    "write",
                    serde_json::json!({ "file_path": "link", "content": "b" }),
                ),
                (
                    "write",
                    serde_json::json!({ "file_path": "sub/../x", "content": "b" }),
                ),
                // `OpenCode:edit` parses to the same input as search_replace but writes the plain resolved path.
                (
                    "edit",
                    serde_json::json!({ "filePath": "sub/../x", "oldString": "a", "newString": "b" }),
                ),
                (
                    "edit",
                    serde_json::json!({ "filePath": "link", "oldString": "a", "newString": "b" }),
                ),
                (
                    "edit",
                    serde_json::json!({ "filePath": "Screen Shot.txt", "oldString": "", "newString": "b" }),
                ),
            ];
            let mut mismatches = Vec::new();
            for (tool, args) in cases {
                let (_dir, root, fs) = workspace().await;
                let shown = diff_paths(&root, call("c", tool, &args)).await;
                let written = written_path(&root, fs, tool, args.clone()).await;
                if shown != vec![written.clone()] {
                    mismatches.push(format!("{tool} {args}: diff {shown:?}, wrote {written}"));
                }
            }
            assert!(mismatches.is_empty(), "{mismatches:#?}");
        })
        .await;
}

/// When the file system cannot say where the edit lands (here a symlink loop), no diff is sent, so a client that
/// approves edits by their diff path asks the user instead.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn unresolvable_edit_path_sends_no_diff() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_dir, root, _fs) = workspace().await;
            std::os::unix::fs::symlink(root.join("loop"), root.join("loop")).unwrap();
            let args =
                serde_json::json!({ "file_path": "loop", "old_string": "a", "new_string": "b" });
            let shown = diff_paths(&root, call("c", "search_replace", &args)).await;
            assert!(
                shown.is_empty(),
                "no diff for an unresolvable path: {shown:?}"
            );
        })
        .await;
}
