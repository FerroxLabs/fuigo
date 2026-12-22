//! F3 §9 R1-R11: `/rewind` restores shell-made changes from the per-prompt workspace tree snapshots, on temp git repos.
//! Each test drives the prompt lifecycle the shell runs (`begin_prompt`, the first-batch join, `prepare_tool_call`'s
//! flag, `end_prompt`) and then `handle_rewind`.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures write and move files in a test-owned temp repo, never inside a session folder"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use super::*;
use crate::sampling::ConversationItem;
use crate::session::{RewindMode, RewindRequest, RewindResponse};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fixture {
    /// A repo with `files` committed.
    fn new(files: &[(&str, &[u8])]) -> Fixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = dunce::canonicalize(tmp.path()).unwrap().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        for (p, bytes) in files {
            write(&repo.join(p), bytes);
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        Fixture { _tmp: tmp, repo }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.repo.join(rel)
    }

    /// A test actor whose files are the repo on the local disk, with `prompts` user prompts in its conversation.
    async fn actor(&self, prompts: usize) -> SessionActor {
        let (persistence_tx, _) = super::super::support::answering_persistence();
        self.actor_with(prompts, persistence_tx).await
    }

    /// [`Self::actor`] whose persistence messages go to `persistence_tx`.
    async fn actor_with(
        &self,
        prompts: usize,
        persistence_tx: tokio::sync::mpsc::UnboundedSender<
            crate::session::persistence::PersistenceMsg,
        >,
    ) -> SessionActor {
        let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut actor =
            super::super::support::create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx)
                .await;
        actor.tool_context.cwd = fuigo_paths::AbsPathBuf::new(self.repo.clone()).unwrap();
        actor.tool_context.fs = fuigo_workspace::file_system::AsyncFsWrapper::new(Arc::new(
            fuigo_workspace::file_system::LocalFs::new(self.repo.clone()),
        ));
        actor.session_info.cwd = self.repo.to_string_lossy().into_owned();
        let mut snap = actor.chat_state_handle.snapshot().await.unwrap();
        let mut conversation = vec![ConversationItem::system("SYS")];
        for i in 0..prompts {
            let mut user = ConversationItem::user(format!("P{i}"));
            user.set_prompt_index(i);
            conversation.push(user);
            conversation.push(ConversationItem::assistant(format!("A{i}")));
        }
        snap.conversation = conversation;
        snap.prompt_index = prompts;
        snap.prompt_texts = (0..prompts).map(|i| format!("P{i}")).collect();
        snap.last_compaction_prompt_index = None;
        actor.chat_state_handle.restore_snapshot(snap);
        // Shell snapshots are opt-in: these tests turn them on for their own session only.
        super::SNAPSHOTS_ON
            .lock()
            .unwrap()
            .push(actor.session_info.id.0.to_string());
        actor
    }

    /// As [`Self::actor`], with a real shell tool: commands go through the shipped batch path, its first-batch join and
    /// its flag.
    async fn shell_actor(&self, prompts: usize) -> SessionActor {
        let actor = self.actor(prompts).await;
        *actor.agent.borrow_mut() = super::super::support::test_agent_with_tools(vec![
            fuigo_tools::registry::types::ToolConfig {
                id: "FuigoBuild:run_terminal_cmd".into(),
                params: Some(serde_json::json!({ "enabled_background": false }))
                    .map(|v| serde_json::from_value(v).unwrap()),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            },
        ])
        .await;
        actor
            .workspace_ops
            .bind_local_session(
                &actor.session_id_string(),
                self.repo.clone(),
                actor.tool_context.hunk_tracker_handle.clone(),
                actor.agent.borrow().tool_bridge().toolset(),
                None,
                actor.tool_context.peer_influence.clone(),
            )
            .expect("bind_local_session must succeed");
        actor
    }
}

/// One command through the shipped batch path (`execute_tool_calls`): the first batch of a prompt joins its start pass.
async fn command(actor: &SessionActor, command: &str) {
    let call = crate::sampling::types::ToolCallResponse {
        id: format!("cmd-{}", uuid::Uuid::new_v4()),
        kind: "function".into(),
        function: crate::sampling::types::ToolCallFunction::new(
            "run_terminal_cmd",
            serde_json::json!({ "command": command, "description": "rewind probe" }).to_string(),
        ),
    };
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        actor.execute_tool_calls(vec![call]),
    )
    .await
    .expect("the command batch finishes");
}

/// The start pass of `actor`'s prompts waits `delay` first (R8); `None` clears it.
fn start_delay(actor: &SessionActor, delay: Option<std::time::Duration>) {
    let id = actor.session_info.id.0.to_string();
    let mut slots = super::START_DELAY.lock().unwrap();
    slots.retain(|(s, _)| *s != id);
    slots.extend(delay.map(|d| (id, d)));
}

/// One prompt as the shell runs it: start pass, first-batch join, the tools (`shell` stands for a command when
/// `ran`), end pass.
async fn turn(actor: &SessionActor, prompt: usize, ran: bool, tools: impl AsyncFnOnce()) {
    actor.file_state_tracker.begin_prompt(prompt).await;
    actor.shell_snapshot_begin().await;
    actor.shell_snapshot_join().await;
    if ran {
        actor.note_shell_ran().await;
    }
    tools().await;
    actor
        .file_state_tracker
        .end_prompt(&actor.tool_context.fs, prompt)
        .await;
    actor.shell_snapshot_end(prompt).await;
}

/// A file tool's write as the tools make it: the before-image, a replacing write through `LocalFs` (a new file object,
/// links written through) that reports what it left at the path (R-42, R-45 (c)), sent on as the bridge does.
async fn file_tool_write(actor: &SessionActor, fx: &Fixture, rel: &str, bytes: &[u8]) {
    let path = fx.path(rel);
    let before = std::fs::read(&path)
        .ok()
        .map(|b| String::from_utf8(b).unwrap());
    let identity = fuigo_tools::computer::types::AsyncFileSystem::write_file_identity(
        &fuigo_tools::computer::local::LocalFs,
        &path,
        bytes,
    )
    .await
    .unwrap();
    let prompt = actor
        .file_state_tracker
        .current_prompt_index()
        .await
        .unwrap();
    actor
        .file_state_tracker
        .add_written_snapshot_for_prompt(prompt, &path, &fx.repo, before, identity)
        .await;
}

/// A file-tool record from before R-42 (no identity): before-image first, then the write in place.
async fn legacy_file_tool_write(actor: &SessionActor, fx: &Fixture, rel: &str, bytes: &[u8]) {
    actor
        .file_state_tracker
        .capture_file_state_with_fs(&actor.tool_context.fs, &fx.path(rel), &fx.repo)
        .await
        .unwrap();
    write(&fx.path(rel), bytes);
}

/// A current-thread runtime inside a `LocalSet`, as the session actor runs (it spawns local tasks).
fn local<F: std::future::Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, f)
}

async fn rewind(
    actor: &SessionActor,
    target: usize,
    mode: RewindMode,
    force: bool,
) -> RewindResponse {
    actor
        .handle_rewind(RewindRequest {
            approved_conflicts: None,
            target_prompt_index: target,
            force,
            mode,
        })
        .await
        .expect("handle_rewind")
}

#[test]
fn r1_a_file_a_command_created_is_removed_by_rewind_all() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("gen.txt"), b"generated")
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(!fx.path("gen.txt").exists(), "the command's file is gone");
        assert!(
            resp.reverted_files.contains(&"gen.txt".to_owned()),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"a");
    })
}

/// Turning the feature off only stops new snapshots: snapshots the session took while it was on still rewind its
/// command and file-tool changes, and a later command turn shows as "shell changes unknown".
#[test]
fn turning_snapshots_off_still_rewinds_snapshots_taken_while_on() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("gen.txt"), b"generated");
            file_tool_write(&actor, &fx, "a.txt", b"by the file tool").await;
        })
        .await;
        // Off from here, as after a restart with the config key off: nothing is cached.
        let id = actor.session_info.id.0.to_string();
        super::SNAPSHOTS_ON.lock().unwrap().retain(|s| *s != id);
        actor
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .store = None;
        turn(&actor, 1, true, async || {
            write(&fx.path("later.txt"), b"later")
        })
        .await;
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(!points[0].shell_unknown, "{points:?}");
        assert!(points[1].shell_unknown, "{points:?}");
        assert_eq!(
            points[1].shell_note.as_deref(),
            Some("shell snapshots are off")
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(!fx.path("gen.txt").exists(), "the command's file is gone");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
        assert!(
            fx.path("later.txt").exists(),
            "never snapshotted, so it stays"
        );
        assert!(
            actor
                .file_state_tracker
                .shell_snapshots()
                .lock()
                .await
                .store
                .as_ref()
                .is_some_and(|s| s.is_err()),
            "reading old snapshots never turns capture back on"
        );
    })
}

#[test]
fn r2_a_command_then_a_file_tool_in_one_prompt_restores_the_prompt_start() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by the shell");
            file_tool_write(&actor, &fx, "a.txt", b"by the file tool").await;
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
    })
}

#[test]
fn r3_a_user_edit_after_the_turn_is_a_conflict_and_a_preview_changes_nothing() {
    local(async {
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("gen.txt"), b"generated")
        })
        .await;
        write(&fx.path("gen.txt"), b"the user's edit");
        let resp = rewind(&actor, 0, RewindMode::All, false).await;
        assert!(!resp.success);
        assert_eq!(resp.conflicts.len(), 1, "{resp:?}");
        assert_eq!(resp.conflicts[0].path, "gen.txt");
        assert_eq!(resp.conflicts[0].conflict_type, "modified_externally");
        assert_eq!(
            std::fs::read(fx.path("gen.txt")).unwrap(),
            b"the user's edit"
        );
    })
}

#[test]
fn r4_feature_off_marks_the_prompt_unknown() {
    local(async {
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        // Off for this session, as the config key or env would leave it.
        actor
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .store = Some(Err(
            fuigo_workspace::session::shell_snapshot::DisabledReason::FeatureOff,
        ));
        turn(&actor, 0, true, async || {
            write(&fx.path("gen.txt"), b"generated")
        })
        .await;
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(points[0].shell_unknown, "{points:?}");
        assert_eq!(
            points[0].shell_note.as_deref(),
            Some("shell snapshots are off")
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(
            fx.path("gen.txt").exists(),
            "nothing was saved, so it stays"
        );
    })
}

/// With no config, a session takes no shell snapshots: a command turn shows as "shell changes unknown" and the rewind
/// leaves what the command changed as it is.
#[test]
fn by_default_a_command_turn_takes_no_snapshot_and_shows_unknown() {
    local(async {
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        let id = actor.session_info.id.0.to_string();
        super::SNAPSHOTS_ON.lock().unwrap().retain(|s| *s != id);
        turn(&actor, 0, true, async || {
            write(&fx.path("gen.txt"), b"generated")
        })
        .await;
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(points[0].shell_unknown, "{points:?}");
        assert_eq!(
            points[0].shell_note.as_deref(),
            Some("shell snapshots are off")
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(fx.path("gen.txt").exists());
    })
}

#[cfg(unix)]
#[test]
fn r5_a_path_that_cannot_be_restored_fails_the_rewind_and_keeps_the_windows() {
    local(async {
        // The failure: after the turn, a folder on the path became a link (works as root too, unlike a read-only folder).
        let fx = Fixture::new(&[("d/keep.txt", b"k")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("d/gen.txt"), b"generated")
        })
        .await;
        std::fs::rename(fx.path("d"), fx.path("d2")).unwrap();
        std::os::unix::fs::symlink(fx.path("d2"), fx.path("d")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.error.as_deref().unwrap_or("").contains("d/gen.txt"),
            "{resp:?}"
        );
        assert!(
            fx.path("d2/gen.txt").exists(),
            "nothing through the link was touched"
        );
        assert_eq!(
            actor.chat_state_handle.get_prompt_index().await,
            1,
            "conversation not rewound"
        );
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert_eq!(point.shell_windows.len(), 1, "the window is kept (P111)");
    })
}

#[test]
fn r6_a_fold_keeps_capture_times_so_the_file_tool_image_wins() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"A")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"B").await
        })
        .await;
        turn(&actor, 1, true, async || write(&fx.path("a.txt"), b"C")).await;
        let resp = rewind(&actor, 1, RewindMode::ConversationOnly, true).await;
        assert!(resp.success, "{resp:?}");
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
    })
}

#[test]
fn r7_a_moved_head_is_reported_and_left_alone() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        let before = git(&fx.repo, &["rev-parse", "HEAD"]);
        turn(&actor, 0, true, async || {
            write(&fx.path("b.txt"), b"b");
            git(&fx.repo, &["add", "b.txt"]);
            git(&fx.repo, &["commit", "-q", "-m", "by a command"]);
        })
        .await;
        let after = git(&fx.repo, &["rev-parse", "HEAD"]);
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        let moved = resp.head_moved.expect("HEAD moved");
        assert_eq!(
            (moved.from.as_str(), moved.to.as_str()),
            (&before[..7], &after[..7])
        );
        assert_eq!(
            git(&fx.repo, &["rev-parse", "HEAD"]),
            after,
            "HEAD is never moved"
        );
        assert!(!fx.path("b.txt").exists());
    })
}

/// R8 through the shipped batch path (Astra R3 M): the first command waits for a slow start pass, so the start tree
/// predates it and the rewind removes the file it made.
#[test]
fn r8_a_slow_start_pass_holds_the_first_tool() {
    local(async {
        let fx = Fixture::new(&[]);
        let actor = fx.shell_actor(1).await;
        start_delay(&actor, Some(std::time::Duration::from_millis(200)));
        actor.file_state_tracker.begin_prompt(0).await;
        actor.shell_snapshot_begin().await;
        let at = std::time::Instant::now();
        let gen_file = fx.path("gen.txt");
        command(&actor, &format!("echo g > '{}'", gen_file.display())).await;
        start_delay(&actor, None);
        assert!(
            at.elapsed() >= std::time::Duration::from_millis(200),
            "{:?}",
            at.elapsed()
        );
        assert!(gen_file.exists(), "the command ran");
        actor
            .file_state_tracker
            .end_prompt(&actor.tool_context.fs, 0)
            .await;
        actor.shell_snapshot_end(0).await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert_eq!(point.shell_windows.len(), 1, "{point:?}");
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(!gen_file.exists(), "the start tree predates the command");
    })
}

#[test]
fn r9_the_newest_after_state_across_both_domains_is_the_baseline() {
    local(async {
        // A file tool edited the path after the window: its after-image is the baseline, so the preview is clean.
        let fx = Fixture::new(&[("a.txt", b"0")]);
        let actor = fx.actor(5).await;
        turn(&actor, 2, true, async || write(&fx.path("a.txt"), b"shell")).await;
        turn(&actor, 4, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"tool").await
        })
        .await;
        let resp = rewind(&actor, 2, RewindMode::FilesOnly, false).await;
        assert!(resp.conflicts.is_empty(), "{resp:?}");

        // A no-op window never launders a user edit made between turns.
        let fx = Fixture::new(&[("a.txt", b"0")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, true, async || write(&fx.path("a.txt"), b"shell")).await;
        write(&fx.path("a.txt"), b"user");
        turn(&actor, 1, true, async || {}).await;
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, false).await;
        assert_eq!(resp.conflicts.len(), 1, "{resp:?}");
        assert_eq!(resp.conflicts[0].conflict_type, "modified_externally");
    })
}

#[test]
fn r10_files_on_another_machine_take_no_snapshot() {
    local(async {
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        // What `shell_snapshots_off` gives a proxy-mode session (`workspace_ops.is_proxy()`).
        actor
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .store = Some(Err(
            fuigo_workspace::session::shell_snapshot::DisabledReason::NotLocal,
        ));
        turn(&actor, 0, true, async || write(&fx.path("gen.txt"), b"g")).await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(
            point.shell_ran && point.shell_windows.is_empty(),
            "{point:?}"
        );
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(points[0].shell_unknown);
        assert_eq!(
            points[0].shell_note.as_deref(),
            Some("the files are on another machine")
        );
    })
}

#[test]
fn r11_an_inner_call_that_resolves_to_a_command_sets_the_flag() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        *actor.agent.borrow_mut() = super::super::support::test_agent_with_tools(vec![
            fuigo_tools::registry::types::ToolConfig {
                id: "FuigoBuild:run_terminal_cmd".into(),
                params: Some(serde_json::json!({ "enabled_background": false }))
                    .map(|v| serde_json::from_value(v).unwrap()),
                name_override: None,
                params_name_overrides: None,
                description_override: None,
                behavior_version: None,
                kind: None,
            },
        ])
        .await;
        actor.file_state_tracker.begin_prompt(0).await;
        actor.shell_snapshot_begin().await;
        // No batch joined: a call reaching `prepare_tool_call` directly (an inner call) still sets the flag.
        let call = crate::sampling::types::ToolCallResponse {
            id: "inner-1".into(),
            kind: "function".into(),
            function: crate::sampling::types::ToolCallFunction::new(
                "run_terminal_cmd",
                r#"{"command":"./probe-f3-inner.sh","description":"inner call"}"#,
            ),
        };
        let mut deferred = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            actor.prepare_tool_call(call, &mut deferred),
        )
        .await;
        assert!(
            actor
                .file_state_tracker
                .shell_snapshots()
                .lock()
                .await
                .shell_ran
        );
        actor.shell_snapshot_join().await;
        write(&fx.path("gen.txt"), b"g");
        actor
            .file_state_tracker
            .end_prompt(&actor.tool_context.fs, 0)
            .await;
        actor.shell_snapshot_end(0).await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(point.shell_ran);
        assert_eq!(point.shell_windows.len(), 1, "the window is kept");
    });
}

#[test]
fn a_prompt_with_no_command_drops_its_start_tree() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {}).await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(
            !point.shell_ran && point.shell_windows.is_empty(),
            "{point:?}"
        );
    })
}

#[test]
fn the_picker_counts_shell_changes_and_offers_a_shell_only_prompt_for_files() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"changed");
            write(&fx.path("new.txt"), b"new");
        })
        .await;
        let points = actor.get_rewind_points().await.rewind_points;
        assert_eq!(points[0].shell_files, 2, "{points:?}");
        assert!(points[0].has_file_changes && !points[0].shell_unknown);
    })
}

// R-23: one tri-state. Unknown is a conflict in the preview and a not-restored line in the result; a window that cannot
// be read refuses the rewind before anything changes.

#[test]
fn r23_a_window_that_cannot_be_read_refuses_the_rewind() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by the shell");
            write(&fx.path("gen.txt"), b"generated");
        })
        .await;
        // The store loses its objects: the window's trees cannot be read.
        let store = crate::session::persistence::session_dir(&actor.session_info)
            .join(fuigo_workspace::session::shell_snapshot::STORE_DIR);
        std::fs::remove_dir_all(store.join("objects")).unwrap();
        std::fs::create_dir_all(store.join("objects")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.error
                .as_deref()
                .unwrap_or("")
                .contains("Nothing was changed"),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"by the shell");
        assert!(fx.path("gen.txt").exists());
        assert_eq!(actor.chat_state_handle.get_prompt_index().await, 1);
    })
}

#[test]
fn r23_unknown_is_a_preview_conflict_and_a_not_restored_line() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        write(&fx.path(".git/info/exclude"), b"play/\n");
        write(&fx.path("play/p.txt"), b"hidden by the ignore rule");
        let actor = fx.actor(1).await;
        // The command removes the ignore rule: play/p.txt appears, but its state before the turn was never read.
        turn(&actor, 0, true, async || {
            write(&fx.path(".git/info/exclude"), b"")
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        assert!(
            preview
                .conflicts
                .iter()
                .any(|c| c.path.starts_with("play") && c.conflict_type == "state_unknown"),
            "{preview:?}"
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path.starts_with("play")),
            "{resp:?}"
        );
        assert_eq!(
            std::fs::read(fx.path("play/p.txt")).unwrap(),
            b"hidden by the ignore rule"
        );
    })
}

/// R-23 ctime guard: a command renames a tracked file. The old name comes back; the new name existed before the turn
/// (its birth time is older), so it is a not-restored line and the rewind still succeeds.
#[test]
fn r23_a_file_older_than_the_turn_is_not_restored_not_a_failure() {
    local(async {
        let fx = Fixture::new(&[("old.txt", b"o")]);
        let actor = fx.actor(1).await;
        std::thread::sleep(std::time::Duration::from_millis(20));
        turn(&actor, 0, true, async || {
            std::fs::rename(fx.path("old.txt"), fx.path("new.txt")).unwrap()
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("old.txt")).unwrap(), b"o");
        assert!(fx.path("new.txt").exists());
        assert!(
            resp.not_restored.iter().any(|n| n.path == "new.txt"),
            "{resp:?}"
        );
    })
}

/// Astra H2: a folder skipped by an earlier window keeps everything below it, even when a later window lists it.
#[test]
fn r23_a_skipped_ancestor_in_an_earlier_window_holds_across_windows() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(2).await;
        // Prompt 0: a command makes a nested repo; its contents are never listed.
        turn(&actor, 0, true, async || {
            write(&fx.path("nr/a.c"), b"nested");
            git(&fx.path("nr"), &["init", "-q"]);
        })
        .await;
        // Between prompts its .git goes; prompt 1's command deletes nr/a.c, which prompt 1's window saw.
        std::fs::remove_dir_all(fx.path("nr/.git")).unwrap();
        turn(&actor, 1, true, async || {
            std::fs::remove_file(fx.path("nr/a.c")).unwrap()
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "nr/a.c"),
            "{resp:?}"
        );
        assert!(
            !fx.path("nr/a.c").exists(),
            "not written back from prompt 1's start"
        );
    })
}

/// Astra H1: a command changes a file, a file tool edits it, a command puts the start bytes back. The window's net diff
/// omits it; the prompt-start state still wins over the file tool's mid-turn image.
#[test]
fn r23_the_window_start_applies_to_a_file_tool_target_the_diff_omits() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by the shell");
            file_tool_write(&actor, &fx, "a.txt", b"by the file tool").await;
            write(&fx.path("a.txt"), b"start");
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::FilesOnly, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
    })
}

/// Fable: a file-tool revert never writes through a folder link an undone window touched.
#[cfg(unix)]
#[test]
fn r23_a_file_tool_revert_never_writes_through_a_touched_link() {
    local(async {
        let fx = Fixture::new(&[("keep", b"k")]);
        let outside = fx._tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fx.path("d")).unwrap();
        let actor = fx.actor(1).await;
        let mut plan = ShellRewindPlan {
            store: Some(actor.shell_store().await.unwrap()),
            ..Default::default()
        };
        let cwd = fx.repo.clone();
        let file = |p: &str| FlexiblePath::Absolute(fx.path(p));
        assert!(
            !plan.through_link(&file("d/x"), &cwd),
            "an untouched link is the user's"
        );
        plan.touched.insert("d".to_owned());
        assert!(plan.through_link(&file("d/x"), &cwd));
        assert!(plan.through_link(&file("d/sub/x"), &cwd));
        assert!(!plan.through_link(&file("keep"), &cwd));
        plan.touched = ["".to_owned()].into();
        assert!(plan.through_link(&file("d/x"), &cwd), "a whole-scope skip");
    })
}

/// Fable: turn 1's file tool edits d/x; turn 2's command swaps folder d for a link to an outside folder. The preview
/// flags d/x, and the rewind never writes through the link: the link goes first, then d/x comes back.
#[cfg(unix)]
#[test]
fn r23_a_linked_folder_swap_never_reverts_a_file_tool_edit_through_the_link() {
    local(async {
        let fx = Fixture::new(&[("d/x", b"inside")]);
        let outside = fx._tmp.path().join("shared");
        write(&outside.join("x"), b"outside x");
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "d/x", b"by the file tool").await
        })
        .await;
        turn(&actor, 1, true, async || {
            std::fs::rename(fx.path("d"), fx.path("d.real")).unwrap();
            std::os::unix::fs::symlink(&outside, fx.path("d")).unwrap();
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        assert!(
            preview.conflicts.iter().any(|c| c.path == "d/x"),
            "{preview:?}"
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(std::fs::read(outside.join("x")).unwrap(), b"outside x");
        assert!(resp.success, "{resp:?}");
        assert!(fx.path("d").symlink_metadata().unwrap().is_dir());
        assert_eq!(std::fs::read(fx.path("d/x")).unwrap(), b"inside");
    })
}

// R3 review fixes (R-30). Each test failed on 6da53a8d+b92eb891.

/// Fable/Astra R3 High 1: turn 0's file tool edits cfg.json; turn 1's command swaps the file itself for a link to a file
/// outside the workspace. The link is never written through: cfg.json is a preview conflict and a not-restored line.
#[cfg(unix)]
#[test]
fn r30_a_file_swapped_for_a_link_is_never_written_through() {
    local(async {
        let fx = Fixture::new(&[("cfg.json", b"orig")]);
        let outside = fx._tmp.path().join("shared.json");
        write(&outside, b"outside");
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "cfg.json", b"by the file tool").await
        })
        .await;
        turn(&actor, 1, true, async || {
            std::fs::remove_file(fx.path("cfg.json")).unwrap();
            std::os::unix::fs::symlink(&outside, fx.path("cfg.json")).unwrap();
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside", "{resp:?}");
        assert!(
            preview.conflicts.iter().any(|c| c.path == "cfg.json")
                && !preview.clean_files.iter().any(|c| c == "cfg.json"),
            "{preview:?}"
        );
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "cfg.json"),
            "{resp:?}"
        );
        assert!(
            fx.path("cfg.json")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    })
}

/// Astra R3 High 2: a command moves aside a file the start pass could not vouch for (git-ignored, or a secret name), a
/// file tool creates that path (before-image "absent"), and a command moves the original back. Its state before the
/// turn is Unknown, so it is never deleted or written: a not-restored line.
#[test]
fn r30_an_unknown_start_never_falls_through_to_a_file_tool_restore() {
    local(async {
        let fx = Fixture::new(&[(".gitignore", b"local.cfg\n")]);
        write(&fx.path("local.cfg"), b"ignored original");
        write(&fx.path(".env"), b"secret original");
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            for name in ["local.cfg", ".env"] {
                let aside = fx.path(&format!("{name}.aside"));
                std::fs::rename(fx.path(name), &aside).unwrap();
                file_tool_write(&actor, &fx, name, b"by the file tool").await;
                std::fs::rename(&aside, fx.path(name)).unwrap();
            }
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(
            std::fs::read(fx.path("local.cfg")).ok().as_deref(),
            Some(&b"ignored original"[..]),
            "{resp:?}"
        );
        assert_eq!(
            std::fs::read(fx.path(".env")).ok().as_deref(),
            Some(&b"secret original"[..]),
            "{resp:?}"
        );
        assert!(resp.success, "{resp:?}");
        for name in ["local.cfg", ".env"] {
            assert!(
                resp.not_restored.iter().any(|n| n.path == name),
                "{name}: {resp:?}"
            );
        }
    })
}

/// Astra/Grok R3 High 3: a hook of another handler type (HTTP here) runs no command, so it never opens a window.
#[test]
fn r30_only_a_command_hook_counts() {
    local(async {
        use fuigo_hooks::config::{HandlerType, HookSpec};
        use fuigo_hooks::event::HookEventName;
        let fx = Fixture::new(&[]);
        let actor = fx.actor(1).await;
        let spec = |name: &str, event: HookEventName, handler_type: HandlerType| HookSpec {
            name: name.into(),
            event,
            handler_type,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: None,
            command_raw: None,
            args: None,
            shell: None,
            url: Some("http://127.0.0.1:9/hook".into()),
            url_raw: Some("http://127.0.0.1:9/hook".into()),
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer: fuigo_hooks::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        };
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        registry.append_specs(vec![
            spec("t/http-pre", HookEventName::PreToolUse, HandlerType::Http),
            spec("t/http-post", HookEventName::PostToolUse, HandlerType::Http),
            spec("t/cmd-pre", HookEventName::PreToolUse, HandlerType::Command),
            spec(
                "t/cmd-post",
                HookEventName::PostToolUse,
                HandlerType::Command,
            ),
        ]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        assert!(
            !actor.is_shell_class_call("read_file"),
            "no hook counts before it runs"
        );
        use fuigo_hooks::result::HookRunResult as R;
        let ran = |name: &str| R::Success {
            hook_name: name.into(),
            elapsed: std::time::Duration::ZERO,
            http_info: None,
            system_message: None,
        };
        let pre = HookEventName::PreToolUse;
        assert!(
            !actor.ran_command_hook(pre, &[ran("t/http-pre")]),
            "an HTTP hook ran"
        );
        assert!(
            !actor.ran_command_hook(
                pre,
                &[R::Skipped {
                    hook_name: "t/cmd-pre".into()
                }]
            ),
            "a command hook that was skipped"
        );
        assert!(actor.ran_command_hook(pre, &[ran("t/http-pre"), ran("t/cmd-pre")]));
        assert!(
            actor.ran_command_hook(
                pre,
                &[R::Blocked {
                    hook_name: "t/cmd-pre".into(),
                    detail: "denied".into(),
                    elapsed: std::time::Duration::ZERO,
                    http_info: None,
                    system_message: None,
                }]
            ),
            "a command hook that denied the tool still ran"
        );
        assert!(actor.command_hook_matches(HookEventName::PostToolUse, "read_file"));
        // Without the command PostToolUse hook only HTTP ones match.
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        registry.append_specs(vec![spec(
            "t/http-post",
            HookEventName::PostToolUse,
            HandlerType::Http,
        )]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        assert!(!actor.command_hook_matches(HookEventName::PostToolUse, "read_file"));
    })
}

/// R-30(a): a session whose commands run in the ACP client's terminal takes no snapshot of this process's files.
#[test]
fn r30_commands_in_the_client_terminal_take_no_snapshot() {
    local(async {
        let fx = Fixture::new(&[]);
        let mut actor = fx.actor(1).await;
        actor.commands_on_client = true;
        turn(&actor, 0, true, async || write(&fx.path("gen.txt"), b"g")).await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(
            point.shell_ran && point.shell_windows.is_empty(),
            "{point:?}"
        );
        let points = actor.get_rewind_points().await.rewind_points;
        assert_eq!(
            points[0].shell_note.as_deref(),
            Some("the files are on another machine")
        );
    })
}

/// Fable R3 M2: a command turns file x into a folder holding x/a. x/a is Unknown (a non-folder on its way at the start,
/// R-23) and x cannot go back over a folder that holds files: both are not-restored lines, and the rewind succeeds.
#[test]
fn r30_a_file_that_became_a_folder_is_not_restored_not_a_failure() {
    local(async {
        let fx = Fixture::new(&[("x", b"file")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            std::fs::remove_file(fx.path("x")).unwrap();
            write(&fx.path("x/a"), b"a");
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("x/a")).unwrap(), b"a");
        for p in ["x", "x/a"] {
            assert!(
                resp.not_restored.iter().any(|n| n.path == p),
                "{p}: {resp:?}"
            );
        }
    })
}

/// Fable R3 M3: a git-ignored folder swapped for a link to an outside folder. A file-tool revert below it never goes
/// through the link: a not-restored line.
#[cfg(unix)]
#[test]
fn r30_an_ignored_folder_swapped_for_a_link_is_never_written_through() {
    local(async {
        let fx = Fixture::new(&[(".gitignore", b"out\n")]);
        write(&fx.path("out/x"), b"inside");
        let outside = fx._tmp.path().join("shared");
        write(&outside.join("x"), b"outside x");
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "out/x", b"by the file tool").await
        })
        .await;
        turn(&actor, 1, true, async || {
            std::fs::rename(fx.path("out"), fx.path("out.real")).unwrap();
            std::os::unix::fs::symlink(&outside, fx.path("out")).unwrap();
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(
            std::fs::read(outside.join("x")).unwrap(),
            b"outside x",
            "{resp:?}"
        );
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "out/x"),
            "{resp:?}"
        );
    })
}

// R-42 (Sean: "Record the file, keep feature"): a file-tool target is written or deleted only while its path still holds
// what the tool's newest write left there, with or without a window. Each test failed on 8216322b unless it says so.

/// R-42 (2), (8): a file tool edits cfg.json, then a command swaps it for a link to a file outside the workspace. With a
/// window, and with none (the start pass past its 3 s bound, the 3.5 s start delay), the link is never written through.
#[cfg(unix)]
#[test]
fn r42_a_target_swapped_for_a_link_is_never_written_through_with_or_without_a_window() {
    for window in [true, false] {
        local(async {
            let fx = Fixture::new(&[("cfg.json", b"orig")]);
            let outside = fx._tmp.path().join("shared.json");
            write(&outside, b"outside");
            let actor = fx.shell_actor(1).await;
            if !window {
                // The one test that forces the production 3 s bound to expire (R-45 (d)).
                super::PRODUCTION_START_JOIN
                    .lock()
                    .unwrap()
                    .push(actor.session_info.id.0.to_string());
                start_delay(&actor, Some(std::time::Duration::from_millis(3500)));
            }
            actor.file_state_tracker.begin_prompt(0).await;
            actor.shell_snapshot_begin().await;
            command(&actor, "true").await;
            file_tool_write(&actor, &fx, "cfg.json", b"by the file tool").await;
            command(
                &actor,
                &format!(
                    "rm '{0}' && ln -s '{1}' '{0}'",
                    fx.path("cfg.json").display(),
                    outside.display()
                ),
            )
            .await;
            start_delay(&actor, None);
            actor
                .file_state_tracker
                .end_prompt(&actor.tool_context.fs, 0)
                .await;
            actor.shell_snapshot_end(0).await;
            let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
            assert_eq!(point.shell_windows.is_empty(), !window, "{point:?}");
            let preview = rewind(&actor, 0, RewindMode::All, false).await;
            let resp = rewind(&actor, 0, RewindMode::All, true).await;
            assert_eq!(
                std::fs::read(&outside).unwrap(),
                b"outside",
                "window {window}: {resp:?}"
            );
            assert!(resp.success, "window {window}: {resp:?}");
            if window {
                // The window saw the swap: the start tree puts the file back over the link.
                let meta = fx.path("cfg.json").symlink_metadata().unwrap();
                assert!(meta.is_file(), "{resp:?}");
                assert_eq!(std::fs::read(fx.path("cfg.json")).unwrap(), b"orig");
            } else {
                assert!(
                    preview.conflicts.iter().any(|c| c.path == "cfg.json"),
                    "{preview:?}"
                );
                assert!(
                    resp.not_restored.iter().any(|n| n.path == "cfg.json"),
                    "{resp:?}"
                );
            }
        })
    }
}

/// R-42 (A): with no window, a command swaps the folder above a file-tool target for a link to an outside folder that
/// lacks the file. The path is absent now, and a link is on the way: it is not recreated through the link.
#[cfg(unix)]
#[test]
fn r42_a_folder_swapped_for_a_link_without_a_window_is_never_written_through() {
    local(async {
        let fx = Fixture::new(&[("d/x", b"inside")]);
        let outside = fx._tmp.path().join("shared");
        std::fs::create_dir_all(&outside).unwrap();
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "d/x", b"by the file tool").await;
            std::fs::rename(fx.path("d"), fx.path("d.real")).unwrap();
            std::os::unix::fs::symlink(&outside, fx.path("d")).unwrap();
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!outside.join("x").exists(), "{resp:?}");
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "d/x"),
            "{resp:?}"
        );
    })
}

/// R-42 (3): a file tool edits `.env` (a secret name the snapshot never saves) in a turn that ran a command. 1.0.50
/// restores it, and so does this: the path still holds what the tool left.
#[test]
fn r42_an_env_edit_in_a_command_turn_is_restored() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        write(&fx.path(".env"), b"secret original");
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by a command");
            file_tool_write(&actor, &fx, ".env", b"by the file tool").await;
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(
            std::fs::read(fx.path(".env")).unwrap(),
            b"secret original",
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"a");
        assert!(
            !resp.not_restored.iter().any(|n| n.path == ".env"),
            "{resp:?}"
        );
    })
}

/// R-42, trusted path: a file tool edits a tracked file and creates a new one, then a command (a formatter, `sed -i`)
/// replaces both by rename. The window saw the turn, so the tracked file comes back from its start and the new file
/// goes.
#[test]
fn r42_a_formatter_after_a_tool_edit_still_rewinds_in_a_window() {
    local(async {
        let fx = Fixture::new(&[("t.txt", b"orig")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            file_tool_write(&actor, &fx, "t.txt", b"by the tool").await;
            file_tool_write(&actor, &fx, "n.txt", b"new").await;
            for (p, bytes) in [
                ("t.txt", &b"formatted"[..]),
                ("n.txt", &b"new, formatted"[..]),
            ] {
                let tmp = fx.path(&format!("{p}.fmt"));
                write(&tmp, bytes);
                std::fs::rename(&tmp, fx.path(p)).unwrap();
            }
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(
            std::fs::read(fx.path("t.txt")).unwrap(),
            b"orig",
            "{resp:?}"
        );
        assert!(!fx.path("n.txt").exists(), "{resp:?}");
    })
}

/// R-42 (2): the user's own `.env` is a link to a file outside the workspace. A file tool edits it through the link in a
/// command turn; nothing swapped it, so the rewind restores the file through the user's link.
#[cfg(unix)]
#[test]
fn r42_the_users_own_unchanged_link_target_is_restored() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let secrets = fx._tmp.path().join("secrets.env");
        write(&secrets, b"v0");
        std::os::unix::fs::symlink(&secrets, fx.path(".env")).unwrap();
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by a command");
            file_tool_write(&actor, &fx, ".env", b"v1").await;
        })
        .await;
        assert_eq!(std::fs::read(&secrets).unwrap(), b"v1");
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(&secrets).unwrap(), b"v0", "{resp:?}");
        assert!(
            fx.path(".env")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
    })
}

/// R-42 (4): a record without an identity (written before R-42) restores as 1.0.50 did, even over a file another
/// program replaced. Passes on 8216322b too: it guards the legacy path.
#[test]
fn r42_a_legacy_record_restores_as_1_0_50() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {
            legacy_file_tool_write(&actor, &fx, "a.txt", b"by the file tool").await
        })
        .await;
        // An editor saves by renaming a new file over it: another file object.
        write(&fx.path("a.txt.new"), b"saved by an editor");
        std::fs::rename(fx.path("a.txt.new"), fx.path("a.txt")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
    })
}

/// R-42 (6): an enabled `UserPromptSubmit` command hook runs a command outside the turn's tools, so the turn is marked
/// shell-unknown and the picker shows the note. Driven through `handle_prompt`.
#[test]
fn r42_a_user_prompt_submit_command_hook_marks_the_turn_unknown() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let mut actor = fx.actor(0).await;
        actor.hook_resolved_workspace_root = fx.repo.to_string_lossy().into_owned();
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        registry.append_specs(vec![fuigo_hooks::config::HookSpec {
            name: "t/prompt-cmd".into(),
            event: fuigo_hooks::event::HookEventName::UserPromptSubmit,
            handler_type: fuigo_hooks::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: Some(std::path::PathBuf::from("true")),
            command_raw: Some("true".into()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer: fuigo_hooks::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        let actor = Arc::new(actor);
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            Box::pin(actor.handle_prompt(
                "p-hook",
                vec![agent_client_protocol::ContentBlock::Text(
                    agent_client_protocol::TextContent::new("hello"),
                )],
                PromptMode::Agent,
                None,
                None,
                None,
                None,
                false,
                false,
                None,
                None,
                None,
            )),
        )
        .await
        .expect("the turn finishes (a sampler error is fine)");
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(point.shell_ran, "{point:?}");
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(points[0].shell_unknown, "{points:?}");
        assert!(points[0].shell_note.is_some(), "{points:?}");
    })
}

/// R-42 (7), Astra R3 M (rewind.rs:104): a window that skipped a path (here a nested repository a command made) only
/// partly knows the turn, so the picker still shows the unknown note.
#[test]
fn r42_a_window_with_a_skipped_path_shows_the_unknown_note() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("nr/a.c"), b"nested");
            git(&fx.path("nr"), &["init", "-q"]);
        })
        .await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert_eq!(point.shell_windows.len(), 1, "{point:?}");
        assert!(!point.shell_windows[0].skipped.is_empty(), "{point:?}");
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(points[0].shell_unknown, "{points:?}");
        assert!(points[0].shell_note.is_some(), "{points:?}");
    })
}

/// R-45 (b): a command hook that runs on any event marks the turn shell-unknown. Here a `PreCompact` command hook,
/// through the real dispatch: once before turn 0's start pass (the turn ran no command of its own, so it gets no window,
/// Fable R5 M2) and once inside turn 1, which has a window (the picker says it is partly saved).
#[test]
fn r45_a_pre_compact_command_hook_marks_the_turn_unknown() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let mut actor = fx.actor(2).await;
        actor.hook_resolved_workspace_root = fx.repo.to_string_lossy().into_owned();
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        registry.append_specs(vec![fuigo_hooks::config::HookSpec {
            name: "t/compact-cmd".into(),
            event: fuigo_hooks::event::HookEventName::PreCompact,
            handler_type: fuigo_hooks::config::HandlerType::Command,
            configured_matcher: None,
            matcher: None,
            enabled: true,
            command: Some(std::path::PathBuf::from("true")),
            command_raw: Some("true".into()),
            args: None,
            shell: None,
            url: None,
            url_raw: None,
            timeout_ms: 5000,
            fail_closed: false,
            source_dir: std::path::PathBuf::from("/tmp"),
            extra_env: std::collections::HashMap::new(),
            layer: fuigo_hooks::config::HookProvenance::File,
            mcp_tool: None,
            prompt: None,
            model: None,
            continue_on_block: false,
            source_file: None,
            folder: None,
        }]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        let compact = async || {
            let _ = actor
                .dispatch_pre_compact_hook(fuigo_hooks::event::HookPayload::PreCompact {
                    source: "manual".into(),
                    trigger: "manual".into(),
                    custom_instructions: None,
                })
                .await;
        };
        compact().await;
        turn(&actor, 0, false, async || {}).await;
        // Inside turn 1, as a prompt runs it: the prompt's start opened the turn (turn.rs), so the hook is this turn's.
        turn(&actor, 1, false, async || {
            actor
                .file_state_tracker
                .shell_snapshots()
                .lock()
                .await
                .turn_open = true;
            compact().await
        })
        .await;
        let point = actor.file_state_tracker.get_rewind_point(1).await.unwrap();
        assert_eq!(point.shell_windows.len(), 1, "{point:?}");
        let points = actor.get_rewind_points().await.rewind_points;
        for p in &points[..2] {
            assert!(p.shell_unknown && p.shell_note.is_some(), "{points:?}");
        }
    })
}

/// R-55 (b), Fable shape A: a file tool edits `a.txt` in turn 0; in turn 1 a command replaces it, by a rename over it
/// (as `git checkout` and formatters do) or by `sed -i`, and the window sees it. A rewind across both turns restores
/// it. The turn-0 object is kept open, so the command's file cannot reuse its inode.
#[cfg(unix)]
#[test]
fn r55_a_command_replace_the_window_saw_is_restored_across_both_turns() {
    for sed in [false, true] {
        local(async {
            let fx = Fixture::new(&[("a.txt", b"v0\n")]);
            let actor = fx.actor(2).await;
            turn(&actor, 0, false, async || {
                file_tool_write(&actor, &fx, "a.txt", b"v1\n").await
            })
            .await;
            let _turn0 = std::fs::File::open(fx.path("a.txt")).unwrap();
            turn(&actor, 1, true, async || {
                if sed {
                    let st = Command::new("sed")
                        .args(["-i", "s/v1/v2/", "a.txt"])
                        .current_dir(&fx.repo)
                        .status()
                        .unwrap();
                    assert!(st.success());
                } else {
                    write(&fx.path("a.txt.tmp"), b"v2\n");
                    std::fs::rename(fx.path("a.txt.tmp"), fx.path("a.txt")).unwrap();
                }
            })
            .await;
            assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v2\n");
            let preview = rewind(&actor, 0, RewindMode::All, false).await;
            assert!(
                preview.conflicts.is_empty() && preview.not_restored.is_empty(),
                "sed {sed}: {preview:?}"
            );
            let resp = rewind(&actor, 0, RewindMode::All, true).await;
            assert!(resp.success, "sed {sed}: {resp:?}");
            assert!(resp.not_restored.is_empty(), "sed {sed}: {resp:?}");
            assert_eq!(
                std::fs::read(fx.path("a.txt")).unwrap(),
                b"v0\n",
                "sed {sed}"
            );
        })
    }
}

/// R-55 (b) keeps round 3 closed: when the change the window saw made the target a link, it is still not written.
#[cfg(unix)]
#[test]
fn r55_a_command_that_made_the_target_a_link_is_still_not_written_through() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"v0")]);
        let outside = fx._tmp.path().join("outside.txt");
        write(&outside, b"outside");
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"v1").await
        })
        .await;
        turn(&actor, 1, true, async || {
            std::fs::remove_file(fx.path("a.txt")).unwrap();
            std::os::unix::fs::symlink(&outside, fx.path("a.txt")).unwrap();
        })
        .await;
        let _ = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    })
}

/// R-55 (a), Fable shape B, Astra R4 H3: file-tool turns write A, B and C; a rewind to B writes B back as a new file
/// object, and a second rewind, to A, still finds it. Every replaced object is kept open, so a new file cannot reuse an
/// old inode and pass by luck. The first rewind is All, then files-only.
#[cfg(unix)]
#[test]
fn r55_a_second_rewind_after_a_restore_still_restores() {
    for first in [RewindMode::All, RewindMode::FilesOnly] {
        local(async {
            let fx = Fixture::new(&[("a.txt", b"start")]);
            let actor = fx.actor(3).await;
            let mut open = vec![std::fs::File::open(fx.path("a.txt")).unwrap()];
            for (i, v) in [&b"A"[..], b"B", b"C"].into_iter().enumerate() {
                turn(&actor, i, false, async || {
                    file_tool_write(&actor, &fx, "a.txt", v).await
                })
                .await;
                open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
            }
            let resp = rewind(&actor, 2, first, true).await;
            assert!(resp.success, "{first:?}: {resp:?}");
            assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"B");
            open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
            let resp = rewind(&actor, 1, RewindMode::All, true).await;
            assert!(resp.success, "{first:?}: {resp:?}");
            assert!(resp.not_restored.is_empty(), "{first:?}: {resp:?}");
            assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A", "{first:?}");
        })
    }
}

/// R-55 (a): a rewind that stops part way (a folder a command wrote into became a link) has already written a
/// file-tool target back. Once the cause is fixed, the same rewind run again still restores it.
#[cfg(unix)]
#[test]
fn r55_a_retried_partial_rewind_still_restores_what_it_wrote() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start"), ("d/keep.txt", b"k")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"by the tool").await
        })
        .await;
        let _tool = std::fs::File::open(fx.path("a.txt")).unwrap();
        turn(&actor, 1, true, async || {
            write(&fx.path("d/gen.txt"), b"generated")
        })
        .await;
        std::fs::rename(fx.path("d"), fx.path("d2")).unwrap();
        std::os::unix::fs::symlink(fx.path("d2"), fx.path("d")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.reverted_files.contains(&"a.txt".to_owned()),
            "{resp:?}"
        );
        let _restored = std::fs::File::open(fx.path("a.txt")).unwrap();
        std::fs::remove_file(fx.path("d")).unwrap();
        std::fs::rename(fx.path("d2"), fx.path("d")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
        assert!(!fx.path("d/gen.txt").exists());
    })
}

/// R-55: an identity is known, unavailable (an ACP client's file system, Windows) or absent (a legacy record). The
/// last two restore as 1.0.50 did, even over a file another program replaced, and the rewind lists them as not
/// checked; a known one is guarded and not listed.
#[cfg(unix)]
#[test]
fn r55_unavailable_and_legacy_identities_restore_as_1_0_50_and_are_listed() {
    local(async {
        let fx = Fixture::new(&[
            ("known.txt", b"k0"),
            ("client.txt", b"c0"),
            ("old.txt", b"o0"),
        ]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "known.txt", b"k1").await;
            let unavailable = serde_json::from_value(serde_json::json!("unavailable"))
                .expect("an unavailable identity");
            write(&fx.path("client.txt"), b"c1");
            actor
                .file_state_tracker
                .add_written_snapshot_for_prompt(
                    0,
                    &fx.path("client.txt"),
                    &fx.repo,
                    Some("c0".to_owned()),
                    Some(unavailable),
                )
                .await;
            legacy_file_tool_write(&actor, &fx, "old.txt", b"o1").await;
        })
        .await;
        for p in ["client.txt", "old.txt"] {
            write(&fx.path(&format!("{p}.new")), b"saved by an editor");
            std::fs::rename(fx.path(&format!("{p}.new")), fx.path(p)).unwrap();
        }
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        let listed = serde_json::to_value(&preview).unwrap()["unchecked"].clone();
        assert_eq!(
            listed,
            serde_json::json!(["client.txt", "old.txt"]),
            "{preview:?}"
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        for (p, v) in [("known.txt", "k0"), ("client.txt", "c0"), ("old.txt", "o0")] {
            assert_eq!(std::fs::read_to_string(fx.path(p)).unwrap(), v, "{resp:?}");
        }
    })
}

/// R-55 (c): a prompt that runs a `UserPromptSubmit` command hook (`script`, which also touches `ran`) through `first`
/// and never reaches its end leaves no shell mark on the next prompt, which runs no hook at all.
fn r55_a_hook_turn_leaves_no_mark_on_the_next(
    script: &str,
    first: impl AsyncFnOnce(&Arc<SessionActor>),
) {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let ran = fx._tmp.path().join("ran");
        let mut actor = fx.actor(0).await;
        actor.hook_resolved_workspace_root = fx.repo.to_string_lossy().into_owned();
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        let script = format!("touch '{}'; {script}", ran.display());
        registry.append_specs(vec![fuigo_hooks::config::HookSpec {
            event: fuigo_hooks::event::HookEventName::UserPromptSubmit,
            ..super::super::support::pre_tool_use_spec("t/r55-prompt", None, &script)
        }]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        let actor = Arc::new(actor);
        first(&actor).await;
        assert!(ran.exists(), "the hook ran");
        *actor.hook_registry.borrow_mut() = None;
        let next = actor.chat_state_handle.get_prompt_index().await;
        r55_prompt(
            &actor,
            "p-next",
            serde_json::json!({"type": "text", "text": "hello"}),
        )
        .await;
        let point = actor.file_state_tracker.get_rewind_point(next).await;
        assert!(
            !point
                .as_ref()
                .is_some_and(|p| p.shell_ran || p.shell_partial),
            "{point:?}"
        );
    })
}

/// One prompt through `handle_prompt` (a sampler error ends it, which is fine).
async fn r55_prompt(actor: &Arc<SessionActor>, id: &str, block: serde_json::Value) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        Box::pin(actor.handle_prompt(
            id,
            vec![serde_json::from_value(block).unwrap()],
            PromptMode::Agent,
            None,
            None,
            None,
            None,
            false,
            false,
            None,
            None,
            None,
        )),
    )
    .await
    .expect("the prompt finishes");
}

#[test]
fn r55_a_hook_in_a_bang_command_leaves_no_mark() {
    r55_a_hook_turn_leaves_no_mark_on_the_next("true", async |actor| {
        let bang =
            serde_json::json!({"type": "text", "text": "!true", "_meta": {"bash_command": "true"}});
        r55_prompt(actor, "p-bang", bang).await
    })
}

#[test]
fn r55_a_hook_that_blocks_the_prompt_leaves_no_mark() {
    r55_a_hook_turn_leaves_no_mark_on_the_next("echo blocked >&2; exit 2", async |actor| {
        r55_prompt(
            actor,
            "p-block",
            serde_json::json!({"type": "text", "text": "hello"}),
        )
        .await
    })
}

#[test]
fn r55_a_hook_before_an_invalid_prompt_leaves_no_mark() {
    r55_a_hook_turn_leaves_no_mark_on_the_next("true", async |actor| {
        let audio = serde_json::json!({"type": "audio", "data": "", "mimeType": "audio/wav"});
        r55_prompt(actor, "p-invalid", audio).await
    })
}

/// The turn is dropped (a cancel aborts the turn task) once its hook has run, while it waits for SessionStart context.
#[test]
fn r55_a_hook_in_a_cancelled_turn_leaves_no_mark() {
    r55_a_hook_turn_leaves_no_mark_on_the_next("true", async |actor| {
        let (_start_tx, start_rx) = tokio::sync::oneshot::channel();
        *actor.session_start_context.borrow_mut() = Some((
            tokio::time::Instant::now() + std::time::Duration::from_secs(600),
            start_rx,
        ));
        let block = serde_json::json!({"type": "text", "text": "hello"});
        let mut turn = Box::pin(actor.handle_prompt(
            "p-cancel",
            vec![serde_json::from_value(block).unwrap()],
            PromptMode::Agent,
            None,
            None,
            None,
            None,
            false,
            false,
            None,
            None,
            None,
        ));
        let hook_noted = async || {
            let s = format!(
                "{:?}",
                *actor.file_state_tracker.shell_snapshots().lock().await
            );
            s.contains("hook_ran: true") || s.contains("hook_ran_in_turn: true")
        };
        let seen = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::select! {
                _ = &mut turn => panic!("the turn waits for the SessionStart context"),
                _ = async { while !hook_noted().await {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await
                } } => {}
            }
        })
        .await;
        assert!(seen.is_ok(), "the hook was noted");
        drop(turn);
        *actor.session_start_context.borrow_mut() = None;
    })
}

// ── R-65 ──────────────────────────────────────────────────────────────────────────────────────────────────────────────

/// R-65 (1): an actor on the session's real saved files: the production persistence actor on a JSONL store in the
/// session folder, and a chat state that saves through it. `resume`: load that session again, as a restarted Fuigo
/// does (a rewind cut short is finished or undone, then the saved points load lazily from `rewind_points.jsonl`).
async fn saved_actor(
    fx: &Fixture,
    prompts: usize,
    resume: Option<agent_client_protocol::SessionId>,
) -> SessionActor {
    use crate::session::persistence::PersistenceMsg;
    use crate::session::storage::StorageAdapter as _;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let mut actor = fx.actor_with(prompts, tx.clone()).await;
    let resumed = resume.is_some();
    actor.session_info.id = resume.unwrap_or_else(|| {
        agent_client_protocol::SessionId::new(format!("r65-{}", uuid::Uuid::new_v4()))
    });
    let info = actor.session_info.clone();
    let dir = crate::session::persistence::session_dir(&info);
    let storage =
        crate::session::storage::JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
    storage
        .init_session(&info, crate::session::persistence::default_model_id())
        .await
        .unwrap();
    if resumed {
        let _ = storage.reconcile_interrupted_rewind(&info).await;
        actor.file_state_tracker = Arc::new(
            fuigo_workspace::session::file_state::FileStateTracker::with_lazy_source(
                dir.join("rewind_points.jsonl"),
            ),
        );
    }
    let persistence = crate::session::persistence::test_seam::spawn_actor(info, Arc::new(storage));
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            let _ = persistence.send(message);
        }
    });
    let snap = actor.chat_state_handle.snapshot().await.unwrap();
    actor.chat_state_handle = super::super::support::spawn_test_chat_state(
        200_000,
        Box::new(crate::session::chat_persistence::ChannelChatPersistence::new(tx)),
    );
    actor.chat_state_handle.restore_snapshot(snap);
    // The session id changed above: snapshots are turned on for the one it has now.
    super::SNAPSHOTS_ON
        .lock()
        .unwrap()
        .push(actor.session_info.id.0.to_string());
    actor
}

/// Everything sent to persistence so far is done.
async fn flush(actor: &SessionActor) {
    let (respond_to, done) = tokio::sync::oneshot::channel();
    let _ = actor
        .notifications
        .persistence_tx
        .send(crate::session::persistence::PersistenceMsg::FlushAndAck { respond_to });
    let _ = done.await;
}

/// The prompt's row goes to `rewind_points.jsonl`, as the end of a prompt sends it (turn.rs).
async fn save_point(actor: &SessionActor, prompt: usize) {
    let mut point = actor
        .file_state_tracker
        .get_rewind_point(prompt)
        .await
        .unwrap();
    point.normalize_to_relative(actor.tool_context.cwd.as_ref());
    let _ = actor.notifications.persistence_tx.send(
        crate::session::persistence::PersistenceMsg::RewindPoint(point),
    );
    flush(actor).await;
}

/// The session is closed (its persistence lets go of the session folder) and loaded again with `prompts` prompts.
async fn resume(actor: SessionActor, fx: &Fixture, prompts: usize) -> SessionActor {
    let id = actor.session_info.id.clone();
    let _ = actor
        .notifications
        .persistence_tx
        .send(crate::session::persistence::PersistenceMsg::ReleaseWriter);
    flush(&actor).await;
    drop(actor);
    saved_actor(fx, prompts, Some(id)).await
}

/// File-tool turns write A then B; the object each left is kept open, so no new file can reuse its inode.
async fn two_tool_turns(actor: &SessionActor, fx: &Fixture) -> Vec<std::fs::File> {
    let mut open = vec![std::fs::File::open(fx.path("a.txt")).unwrap()];
    for (i, v) in [&b"A"[..], b"B"].into_iter().enumerate() {
        turn(actor, i, false, async || {
            file_tool_write(actor, fx, "a.txt", v).await
        })
        .await;
        save_point(actor, i).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
    }
    open
}

/// R-65 (1): file-tool turns write A, B and C; a rewind to B writes B back; the session is resumed; a rewind to A still
/// restores the file (the saved points hold what the first rewind left).
#[cfg(unix)]
#[test]
fn r65_a_restore_survives_a_resume_between_two_rewinds() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = saved_actor(&fx, 3, None).await;
        let mut open = two_tool_turns(&actor, &fx).await;
        turn(&actor, 2, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"C").await
        })
        .await;
        save_point(&actor, 2).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        let resp = rewind(&actor, 2, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"B");
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        let actor = resume(actor, &fx, 2).await;
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
    })
}

/// R-65 (1): a rewind that stops part way (a folder a command wrote into became a link) has written a file-tool target
/// back; the session is resumed; once the cause is fixed the same rewind restores everything.
#[cfg(unix)]
#[test]
fn r65_a_partial_rewind_then_a_resume_then_the_retry_restores() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start"), ("d/keep.txt", b"k")]);
        let actor = saved_actor(&fx, 2, None).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"by the tool").await
        })
        .await;
        save_point(&actor, 0).await;
        let _tool = std::fs::File::open(fx.path("a.txt")).unwrap();
        turn(&actor, 1, true, async || {
            write(&fx.path("d/gen.txt"), b"generated")
        })
        .await;
        save_point(&actor, 1).await;
        std::fs::rename(fx.path("d"), fx.path("d2")).unwrap();
        std::os::unix::fs::symlink(fx.path("d2"), fx.path("d")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.reverted_files.contains(&"a.txt".to_owned()),
            "{resp:?}"
        );
        let _restored = std::fs::File::open(fx.path("a.txt")).unwrap();
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        let actor = resume(actor, &fx, 2).await;
        std::fs::remove_file(fx.path("d")).unwrap();
        std::fs::rename(fx.path("d2"), fx.path("d")).unwrap();
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"start");
        assert!(!fx.path("d/gen.txt").exists());
    })
}

/// R-65 (1): the rewound conversation cannot be saved, so `rewind_points.jsonl` is put back after the file was already
/// written back; after a resume the same rewind still restores it.
#[cfg(unix)]
#[test]
fn r65_a_rewind_put_back_after_its_writes_still_restores_after_a_resume() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = saved_actor(&fx, 2, None).await;
        let _open = two_tool_turns(&actor, &fx).await;
        crate::session::persistence::test_seam::fail_history_replacements(
            &actor.session_info.id.0,
            1,
        );
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        flush(&actor).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("could not be saved")),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
        let _restored = std::fs::File::open(fx.path("a.txt")).unwrap();
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        let actor = resume(actor, &fx, 2).await;
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
    })
}

/// R-65 (1): Fuigo stops right after the rewind rewrote `rewind_points.jsonl` (its files are written back, the
/// conversation is not). The load undoes that rewind; the same rewind then still restores the file.
#[cfg(unix)]
#[test]
fn r65_a_rewind_undone_at_load_still_restores_what_it_wrote() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = saved_actor(&fx, 2, None).await;
        let _open = two_tool_turns(&actor, &fx).await;
        crate::session::storage::rewind_crash_seam::arm(
            &actor.session_info.id.0,
            crate::session::storage::rewind_crash_seam::Stage::AfterPointsRewrite,
        );
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
        let _restored = std::fs::File::open(fx.path("a.txt")).unwrap();
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        assert!(dir.join("rewind_points.jsonl.pre-rewind").exists());
        let actor = resume(actor, &fx, 2).await;
        assert!(
            !dir.join("rewind_points.jsonl.pre-rewind").exists(),
            "the load reconciled it"
        );
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
    })
}

/// R-65 (4): a file-tool turn writes `a.txt`; a command in the next turn replaces it; a rewind of that turn writes the
/// file back from the shell snapshot (a new file object). The older file-tool record still restores it, in the same
/// session and after a resume.
#[cfg(unix)]
#[test]
fn r65_a_file_the_shell_restore_wrote_is_still_restored_by_an_older_tool_record() {
    for resumed in [false, true] {
        local(async {
            let fx = Fixture::new(&[("a.txt", b"v0\n")]);
            let mut actor = saved_actor(&fx, 2, None).await;
            turn(&actor, 0, false, async || {
                file_tool_write(&actor, &fx, "a.txt", b"v1\n").await
            })
            .await;
            save_point(&actor, 0).await;
            let _turn0 = std::fs::File::open(fx.path("a.txt")).unwrap();
            turn(&actor, 1, true, async || {
                write(&fx.path("a.txt.tmp"), b"v2\n");
                std::fs::rename(fx.path("a.txt.tmp"), fx.path("a.txt")).unwrap();
            })
            .await;
            save_point(&actor, 1).await;
            let _turn1 = std::fs::File::open(fx.path("a.txt")).unwrap();
            let resp = rewind(&actor, 1, RewindMode::All, true).await;
            assert!(resp.success, "resumed {resumed}: {resp:?}");
            assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v1\n");
            let _shell = std::fs::File::open(fx.path("a.txt")).unwrap();
            let dir = crate::session::persistence::session_dir(&actor.session_info);
            if resumed {
                actor = resume(actor, &fx, 1).await;
            }
            let resp = rewind(&actor, 0, RewindMode::All, true).await;
            let _ = std::fs::remove_dir_all(&dir);
            assert!(resp.success, "resumed {resumed}: {resp:?}");
            assert!(resp.not_restored.is_empty(), "resumed {resumed}: {resp:?}");
            assert_eq!(
                std::fs::read(fx.path("a.txt")).unwrap(),
                b"v0\n",
                "resumed {resumed}"
            );
        })
    }
}

/// R-65 (2): the shape-A restore (R-55 (b)) needs the window to have seen the change as known. Here the command also
/// drops the ignore rule that hid `a.txt`, so the window could not vouch for its start: the inode check applies, the
/// preview shows the conflict and the file is left.
#[cfg(unix)]
#[test]
fn r65_a_replace_the_window_marked_unknown_keeps_the_inode_check() {
    local(async {
        let fx = Fixture::new(&[("b.txt", b"b")]);
        write(&fx.path(".git/info/exclude"), b"a.txt\n");
        write(&fx.path("a.txt"), b"v0\n");
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"v1\n").await
        })
        .await;
        let _turn0 = std::fs::File::open(fx.path("a.txt")).unwrap();
        turn(&actor, 1, true, async || {
            write(&fx.path(".git/info/exclude"), b"");
            write(&fx.path("a.txt.tmp"), b"v2\n");
            std::fs::rename(fx.path("a.txt.tmp"), fx.path("a.txt")).unwrap();
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        assert!(
            preview.conflicts.iter().any(|c| c.path == "a.txt"),
            "{preview:?}"
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "a.txt"),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v2\n");
    })
}

/// R-65 (3), Grok R4 Medium: a file-tool target below a path a planned shell delete removes. Here the delete is kept
/// (a link that predates the turn, moved over the folder by the command), so the target cannot be written: the rewind
/// still goes through, with a not-restored line the preview warned about, and nothing is written through the link.
#[cfg(unix)]
#[test]
fn r65_a_target_below_a_delete_the_restore_keeps_is_a_not_restored_line() {
    local(async {
        let fx = Fixture::new(&[("d/x.txt", b"x0")]);
        let outside = fx._tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, fx.path("old")).unwrap();
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "d/x.txt", b"by the tool").await
        })
        .await;
        std::thread::sleep(std::time::Duration::from_millis(20));
        turn(&actor, 1, true, async || {
            std::fs::remove_dir_all(fx.path("d")).unwrap();
            std::fs::rename(fx.path("old"), fx.path("d")).unwrap();
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!outside.join("x.txt").exists(), "{resp:?}");
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.iter().any(|n| n.path == "d/x.txt"),
            "{resp:?}"
        );
        assert!(
            preview.conflicts.iter().any(|c| c.path == "d/x.txt")
                || preview.not_restored.iter().any(|n| n.path == "d/x.txt"),
            "{preview:?}"
        );
    })
}

/// R-65 (3), Fable R4 M2: a turn where only a command hook ran (no tool joined the start pass) still gets its window,
/// so what the hook changed inside the turn can be rewound; the turn keeps its unknown note (R-45 (b)).
#[test]
fn r65_a_turn_where_only_a_hook_ran_keeps_a_window() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let mut actor = fx.actor(0).await;
        actor.hook_resolved_workspace_root = fx.repo.to_string_lossy().into_owned();
        let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
        registry.append_specs(vec![fuigo_hooks::config::HookSpec {
            event: fuigo_hooks::event::HookEventName::UserPromptSubmit,
            ..super::super::support::pre_tool_use_spec("t/r65-prompt", None, "true")
        }]);
        *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
        let actor = Arc::new(actor);
        r55_prompt(
            &actor,
            "p-hook",
            serde_json::json!({"type": "text", "text": "hello"}),
        )
        .await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert_eq!(point.shell_windows.len(), 1, "{point:?}");
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(
            points[0].shell_unknown && points[0].shell_note.is_some(),
            "{points:?}"
        );
    })
}

/// R-65 (3), Fable R4 M3: a device number can change across a remount or a reboot. The same inode on another device
/// is not checked (restored as 1.0.50) and is listed as not checked.
#[cfg(unix)]
#[test]
fn r65_a_device_number_change_alone_restores_and_is_listed_unchecked() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"v0")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"v1").await;
            let Some(FileIdentity::Object { dev, ino, link }) = FileIdentity::of(&fx.path("a.txt"))
            else {
                panic!("a.txt has an identity");
            };
            actor
                .file_state_tracker
                .add_written_snapshot_for_prompt(
                    0,
                    &fx.path("a.txt"),
                    &fx.repo,
                    None,
                    Some(FileIdentity::Object {
                        dev: dev ^ 1,
                        ino,
                        link,
                    }),
                )
                .await;
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(resp.unchecked, vec!["a.txt".to_owned()], "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v0");
    })
}

/// R-65 (3), Fable R4 M5: a file tool's delete records the path as absent (as apply_patch sends it through the bridge),
/// and a rewind brings the file back.
#[cfg(unix)]
#[test]
fn r65_a_tool_delete_is_restored_through_its_absent_identity() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"v0")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, false, async || {
            std::fs::remove_file(fx.path("a.txt")).unwrap();
            actor
                .file_state_tracker
                .add_written_snapshot_for_prompt(
                    0,
                    &fx.path("a.txt"),
                    &fx.repo,
                    Some("v0".into()),
                    Some(FileIdentity::deleted()),
                )
                .await;
        })
        .await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(resp.success, "{resp:?}");
        assert!(
            resp.not_restored.is_empty() && resp.unchecked.is_empty(),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v0");
    })
}

// ── R-71 ──────────────────────────────────────────────────────────────────────────────────────────────────────────────

/// R-71 (1), Fable R5: a file tool writes `a.txt` in turn 0; in turn 1 something copies it and renames the copy over it
/// (as `git stash && git stash pop` does): a new file object with the tool's bytes. A rewind across both turns restores
/// it, with a window for turn 1 and without one. The turn-0 object is kept open, so the copy cannot reuse its inode.
#[cfg(unix)]
#[test]
fn r71_a_same_bytes_replace_after_a_tool_edit_is_restored() {
    for ran in [true, false] {
        local(async {
            let fx = Fixture::new(&[("a.txt", b"v0\n")]);
            let actor = fx.actor(2).await;
            turn(&actor, 0, false, async || {
                file_tool_write(&actor, &fx, "a.txt", b"v1\n").await
            })
            .await;
            let _turn0 = std::fs::File::open(fx.path("a.txt")).unwrap();
            turn(&actor, 1, ran, async || {
                std::fs::copy(fx.path("a.txt"), fx.path("a.txt.tmp")).unwrap();
                std::fs::rename(fx.path("a.txt.tmp"), fx.path("a.txt")).unwrap();
            })
            .await;
            let preview = rewind(&actor, 0, RewindMode::All, false).await;
            assert!(
                preview.conflicts.is_empty() && preview.not_restored.is_empty(),
                "window {ran}: {preview:?}"
            );
            let resp = rewind(&actor, 0, RewindMode::All, true).await;
            assert!(resp.success, "window {ran}: {resp:?}");
            assert!(resp.not_restored.is_empty(), "window {ran}: {resp:?}");
            assert_eq!(
                std::fs::read(fx.path("a.txt")).unwrap(),
                b"v0\n",
                "window {ran}"
            );
        })
    }
}

/// R-71 (2), Astra R5 H1: right after a rewind writes `a.txt` back, another program replaces it. The records take what
/// the rewind's own write left, not what the path holds once the rewind is done, so a later rewind leaves the other
/// program's file alone.
#[cfg(unix)]
#[test]
fn r71_a_restore_takes_its_identity_from_its_own_write() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = fx.actor(2).await;
        let mut open = Vec::new();
        for (i, v) in [&b"v1"[..], b"v2"].into_iter().enumerate() {
            turn(&actor, i, false, async || {
                file_tool_write(&actor, &fx, "a.txt", v).await
            })
            .await;
            open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        }
        let id = actor.session_info.id.0.to_string();
        fn another_program(path: &Path) {
            let other = path.with_extension("other");
            std::fs::write(&other, b"another program").unwrap();
            std::fs::rename(&other, path).unwrap();
        }
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .push((id.clone(), another_program as fn(&Path)));
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .retain(|(s, _)| *s != id);
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"another program");
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert_eq!(
            std::fs::read(fx.path("a.txt")).unwrap(),
            b"another program",
            "{resp:?}"
        );
        assert!(
            resp.not_restored.iter().any(|n| n.path == "a.txt"),
            "{resp:?}"
        );
    })
}

/// R-71 (3), Astra R5 H2: file-tool turns write A, B and C; a rewind to C writes B back, and Fuigo is killed after
/// that write and before `rewind_points.jsonl` is rewritten. The session is resumed (the real load and its lazy saved
/// points); an earlier rewind, to B, still restores A. Every replaced object is kept open.
#[cfg(unix)]
#[test]
fn r71_a_kill_between_the_file_writes_and_the_points_rewrite_then_a_resume_still_restores() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"start")]);
        let actor = saved_actor(&fx, 3, None).await;
        let mut open = two_tool_turns(&actor, &fx).await;
        turn(&actor, 2, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"C").await
        })
        .await;
        save_point(&actor, 2).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        crate::session::storage::rewind_crash_seam::arm(
            &actor.session_info.id.0,
            crate::session::storage::rewind_crash_seam::Stage::AfterFileWrites,
        );
        let resp = rewind(&actor, 2, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"B");
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        let actor = resume(actor, &fx, 3).await;
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
    })
}

/// Fable R5 M2: a command hook ran between prompts (before the next prompt's start pass). The next prompt, which ran
/// no command, gets no window (it could hold none of the hook's changes) and keeps the unknown note.
#[test]
fn r71_a_hook_between_prompts_gives_the_next_prompt_no_window() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        actor
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .hook_ran = true;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"b").await
        })
        .await;
        let point = actor.file_state_tracker.get_rewind_point(0).await.unwrap();
        assert!(point.shell_windows.is_empty(), "{point:?}");
        let points = actor.get_rewind_points().await.rewind_points;
        assert!(
            points[0].shell_unknown && points[0].shell_note.is_some(),
            "{points:?}"
        );
    })
}

// ── R-84 ──────────────────────────────────────────────────────────────────────────────────────────────────────────────

/// R-84 (1), Astra and Grok R6 H1: a file tool writes A in turn 0, a command writes B in turn 1, a file tool writes C in
/// turn 2. A rewind to turn 1 writes A back from the shell snapshot, and Fuigo is killed after that write and before
/// `rewind_points.jsonl` is rewritten. After a resume, a rewind to turn 0 still restores the file. Every replaced
/// object is kept open.
#[cfg(unix)]
#[test]
fn r84_a_kill_after_a_shell_restore_then_a_resume_still_restores() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"v0")]);
        let actor = saved_actor(&fx, 3, None).await;
        let mut open = vec![std::fs::File::open(fx.path("a.txt")).unwrap()];
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"A").await
        })
        .await;
        save_point(&actor, 0).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        turn(&actor, 1, true, async || {
            write(&fx.path("a.txt.tmp"), b"B");
            std::fs::rename(fx.path("a.txt.tmp"), fx.path("a.txt")).unwrap();
        })
        .await;
        save_point(&actor, 1).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        turn(&actor, 2, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"C").await
        })
        .await;
        save_point(&actor, 2).await;
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        crate::session::storage::rewind_crash_seam::arm(
            &actor.session_info.id.0,
            crate::session::storage::rewind_crash_seam::Stage::AfterFileWrites,
        );
        let resp = rewind(&actor, 1, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"A");
        open.push(std::fs::File::open(fx.path("a.txt")).unwrap());
        let dir = crate::session::persistence::session_dir(&actor.session_info);
        let actor = resume(actor, &fx, 3).await;
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(resp.success, "{resp:?}");
        assert!(resp.not_restored.is_empty(), "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"v0");
    })
}

/// R-84 (2), Astra and Grok R6 H2: a file tool writes `a.txt` and `b.txt` in turn 0; in turn 1 (no window) each is
/// replaced by a copy with the same bytes, so the rewind approves both by their bytes. Right after the first is renamed
/// into place, an editor replaces the other with different bytes. The editor's file is kept and listed.
#[cfg(unix)]
#[test]
fn r84_an_editor_replace_between_approval_and_rename_is_kept_and_listed() {
    static EDITED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
    fn editor(path: &Path) {
        let mut edited = EDITED.lock().unwrap();
        if edited.is_none() {
            let other = path.with_file_name(if path.ends_with("a.txt") {
                "b.txt"
            } else {
                "a.txt"
            });
            write(&other.with_extension("editor"), b"editor\n");
            std::fs::rename(other.with_extension("editor"), &other).unwrap();
            *edited = Some(other);
        }
    }
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a0\n"), ("b.txt", b"b0\n")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"a1\n").await;
            file_tool_write(&actor, &fx, "b.txt", b"b1\n").await;
        })
        .await;
        let _turn0 = ["a.txt", "b.txt"].map(|f| std::fs::File::open(fx.path(f)).unwrap());
        turn(&actor, 1, false, async || {
            for f in ["a.txt", "b.txt"] {
                std::fs::copy(fx.path(f), fx.path(f).with_extension("tmp")).unwrap();
                std::fs::rename(fx.path(f).with_extension("tmp"), fx.path(f)).unwrap();
            }
        })
        .await;
        let id = actor.session_info.id.0.to_string();
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .push((id.clone(), editor as fn(&Path)));
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .retain(|(s, _)| *s != id);
        let edited = EDITED
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| panic!("no file was restored: {resp:?}"));
        let name = edited.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(std::fs::read(&edited).unwrap(), b"editor\n", "{resp:?}");
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains(&format!("{name} (could not restore it: {REPLACED})"))),
            "{resp:?}"
        );
    })
}

// ── What a rewind may overwrite ─────────────────────────────────────────────────────────────────────────────────────

/// An execute that names the conflicts the user agreed to overwrite (none after a clean preview), as the pager sends.
async fn rewind_approved(
    actor: &SessionActor,
    target: usize,
    mode: RewindMode,
    approved: &[&str],
) -> RewindResponse {
    actor
        .handle_rewind(RewindRequest {
            approved_conflicts: Some(approved.iter().map(|p| (*p).to_owned()).collect()),
            target_prompt_index: target,
            force: true,
            mode,
        })
        .await
        .expect("handle_rewind")
}

/// A command creates draft.txt; the preview is clean; an editor saves draft.txt before the execute. The execute after
/// a clean preview approved no conflict, so it stops with nothing changed instead of deleting the edit.
#[test]
fn a_file_saved_after_a_clean_preview_stops_the_execute() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("draft.txt"), b"generated")
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::All, false).await;
        assert!(preview.conflicts.is_empty(), "{preview:?}");
        write(&fx.path("draft.txt"), b"the user's new text");
        let resp = rewind_approved(&actor, 0, RewindMode::All, &[]).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.conflicts.iter().any(|c| c.path == "draft.txt"),
            "{resp:?}"
        );
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("Nothing was changed")),
            "{resp:?}"
        );
        assert_eq!(
            std::fs::read(fx.path("draft.txt")).unwrap(),
            b"the user's new text"
        );
        assert_eq!(actor.chat_state_handle.get_prompt_index().await, 1);
        // Approving that conflict is what lets it be overwritten.
        let resp = rewind_approved(&actor, 0, RewindMode::All, &["draft.txt"]).await;
        assert!(resp.success, "{resp:?}");
        assert!(!fx.path("draft.txt").exists());
    })
}

/// A shell write target that was clean when the rewind checked it and is saved by an editor while the rewind runs
/// (here, right after a file-tool restore, before the shell renames) is left as it is and listed, never renamed over.
#[test]
fn a_shell_target_saved_while_the_rewind_runs_is_kept_and_listed() {
    fn editor(path: &Path) {
        write(
            &path.with_file_name("s.txt"),
            b"saved by the editor meanwhile\n",
        );
    }
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a0\n"), ("s.txt", b"s0\n")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"a1\n").await
        })
        .await;
        turn(&actor, 1, true, async || {
            write(&fx.path("s.txt"), b"by the command\n")
        })
        .await;
        let id = actor.session_info.id.0.to_string();
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .push((id.clone(), editor as fn(&Path)));
        let resp = rewind_approved(&actor, 0, RewindMode::FilesOnly, &[]).await;
        super::AFTER_RESTORE_WRITE
            .lock()
            .unwrap()
            .retain(|(s, _)| *s != id);
        assert_eq!(
            std::fs::read(fx.path("a.txt")).unwrap(),
            b"a0\n",
            "{resp:?}"
        );
        assert_eq!(
            std::fs::read(fx.path("s.txt")).unwrap(),
            b"saved by the editor meanwhile\n",
            "{resp:?}"
        );
        assert!(
            resp.not_restored.iter().any(|n| n.path == "s.txt"
                && n.reason == fuigo_workspace::session::shell_snapshot::CHANGED_DURING_REWIND),
            "{resp:?}"
        );
    })
}

/// Turn 0's command changes a.txt; the user adds to it; turn 1's command (a formatter) rewrites it. The current bytes
/// match turn 1's end, but turn 1 started from bytes turn 0 did not leave: the user's change is a conflict, not lost.
#[test]
fn a_user_edit_between_two_command_turns_is_a_conflict() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a0")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by turn 0")
        })
        .await;
        write(
            &fx.path("a.txt"),
            b"by turn 0, then the user's valuable text",
        );
        turn(&actor, 1, true, async || {
            write(&fx.path("a.txt"), b"formatted")
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::FilesOnly, false).await;
        assert!(
            preview
                .conflicts
                .iter()
                .any(|c| c.path == "a.txt" && c.conflict_type == "modified_externally"),
            "{preview:?}"
        );
        let resp = rewind_approved(&actor, 0, RewindMode::FilesOnly, &[]).await;
        assert!(!resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"formatted");
    })
}

/// A command edits t.txt; a file tool deletes it in the next turn; the user recreates it with bytes that are not UTF-8.
/// That file is there, not absent: a conflict, and the execute leaves it.
#[cfg(unix)]
#[test]
fn a_recreated_binary_file_is_not_taken_for_absent() {
    local(async {
        let fx = Fixture::new(&[("t.txt", b"t0")]);
        let actor = fx.actor(2).await;
        turn(&actor, 0, true, async || write(&fx.path("t.txt"), b"t1")).await;
        turn(&actor, 1, false, async || {
            std::fs::remove_file(fx.path("t.txt")).unwrap();
            actor
                .file_state_tracker
                .add_written_snapshot_for_prompt(
                    1,
                    &fx.path("t.txt"),
                    &fx.repo,
                    Some("t1".into()),
                    Some(FileIdentity::deleted()),
                )
                .await;
        })
        .await;
        let binary: &[u8] = &[0xff, 0xfe, 0x00, 0x01];
        write(&fx.path("t.txt"), binary);
        let preview = rewind(&actor, 0, RewindMode::FilesOnly, false).await;
        assert!(
            preview.conflicts.iter().any(|c| c.path == "t.txt"),
            "{preview:?}"
        );
        let resp = rewind_approved(&actor, 0, RewindMode::FilesOnly, &[]).await;
        assert!(!resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("t.txt")).unwrap(), binary);
    })
}

/// A command copies orig.txt to copy.txt and removes orig.txt; then the saved copy of orig.txt is pruned from the object
/// store. The rewind would delete copy.txt and could not bring orig.txt back: it stops before deleting anything.
#[test]
fn a_saved_copy_gone_from_the_store_stops_the_rewind_before_any_delete() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a")]);
        let content: &[u8] = b"uncommitted work that exists nowhere else\n";
        write(&fx.path("orig.txt"), content);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            std::fs::copy(fx.path("orig.txt"), fx.path("copy.txt")).unwrap();
            std::fs::remove_file(fx.path("orig.txt")).unwrap();
        })
        .await;
        write(&fx.path("blob.tmp"), content);
        let id = git(&fx.repo, &["hash-object", "blob.tmp"]);
        std::fs::remove_file(fx.path("blob.tmp")).unwrap();
        let store = crate::session::persistence::session_dir(&actor.session_info)
            .join(fuigo_workspace::session::shell_snapshot::STORE_DIR);
        let mut removed = 0;
        for objects in [store.join("objects"), fx.path(".git/objects")] {
            let loose = objects.join(&id[..2]).join(&id[2..]);
            if std::fs::remove_file(&loose).is_ok() {
                removed += 1;
            }
        }
        assert!(
            removed > 0,
            "the saved copy of orig.txt was not a loose object"
        );
        let resp = rewind(&actor, 0, RewindMode::All, true).await;
        assert!(!resp.success, "{resp:?}");
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("orig.txt") && e.contains("Nothing was changed")),
            "{resp:?}"
        );
        assert_eq!(std::fs::read(fx.path("copy.txt")).unwrap(), content);
        assert_eq!(actor.chat_state_handle.get_prompt_index().await, 1);
    })
}

/// A command edits a script; the user then makes it executable without changing its bytes. That is a change the
/// rewind would undo: a conflict, not clean.
#[cfg(unix)]
#[test]
fn an_executable_bit_set_after_the_turn_is_a_conflict() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let fx = Fixture::new(&[("run.sh", b"echo 0\n")]);
        let actor = fx.actor(1).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("run.sh"), b"echo 1\n")
        })
        .await;
        std::fs::set_permissions(fx.path("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let preview = rewind(&actor, 0, RewindMode::FilesOnly, false).await;
        assert!(
            preview
                .conflicts
                .iter()
                .any(|c| c.path == "run.sh" && c.conflict_type == "modified_externally"),
            "{preview:?}"
        );
    })
}

/// The normal path stays quiet: command turn, file-tool turn, command turn on one file. The last turn starts from the
/// file tool's bytes, not the first turn's, and that is no outside change.
#[test]
fn a_file_tool_turn_between_two_command_turns_is_not_a_conflict() {
    local(async {
        let fx = Fixture::new(&[("a.txt", b"a0")]);
        let actor = fx.actor(3).await;
        turn(&actor, 0, true, async || {
            write(&fx.path("a.txt"), b"by the first command")
        })
        .await;
        turn(&actor, 1, false, async || {
            file_tool_write(&actor, &fx, "a.txt", b"by the file tool").await
        })
        .await;
        turn(&actor, 2, true, async || {
            write(&fx.path("a.txt"), b"by the second command")
        })
        .await;
        let preview = rewind(&actor, 0, RewindMode::FilesOnly, false).await;
        assert!(preview.conflicts.is_empty(), "{preview:?}");
        let resp = rewind_approved(&actor, 0, RewindMode::FilesOnly, &[]).await;
        assert!(resp.success, "{resp:?}");
        assert_eq!(std::fs::read(fx.path("a.txt")).unwrap(), b"a0");
    })
}
