//! Applying a worktree's changes to the main checkout (`workspace.apply_worktree`).

use super::{
    ApplyMode, ApplyWorktreeRequest, CreateWorktreeFromWorktreeRequest, CreateWorktreeRequest,
    WorktreeCopyMode, WorktreeNotificationSender, WorktreeStatus, WorktreeType, apply_worktree,
    create_worktree_from_worktree_sync, create_worktree_streaming,
};
use fuigo_fast_worktree::start_record::{StartState, record_start_state};
use std::path::{Path, PathBuf};

const LOGO_V1: &[u8] = &[0x89, b'P', b'N', b'G', 0, 0xff, 0xfe, 1];
const LOGO_V2: &[u8] = &[0x89, b'P', b'N', b'G', 0, 0xff, 0xfe, 2];

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// A repository with `a.txt` and the binary `logo.bin` committed.
fn main_repo() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    std::fs::write(repo.join("logo.bin"), LOGO_V1).unwrap();
    commit_all(&repo, "init");
    (root, repo)
}

/// [`main_repo`] and a linked worktree of it on `feature`, made by plain git, so it has no start record.
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    fixture_with(|_| {})
}

fn fixture_with(setup: impl Fn(&Path)) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, repo) = main_repo();
    setup(&repo);
    let wt = root.path().join("wt");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ],
    );
    (root, repo, wt)
}

async fn apply(worktree: &Path, mode: ApplyMode) -> serde_json::Value {
    let req = ApplyWorktreeRequest {
        session_id: "s".to_owned(),
        worktree_path: worktree.to_string_lossy().into_owned(),
        mode,
    };
    serde_json::to_value(apply_worktree(&req).await.expect("apply")).unwrap()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[tokio::test]
async fn a_changed_binary_file_is_copied_not_deleted() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (_root, repo, wt) = fixture();
        std::fs::write(wt.join("logo.bin"), LOGO_V2).unwrap();
        commit_all(&wt, "new logo");
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{mode:?}: {out}");
        assert_eq!(
            std::fs::read(repo.join("logo.bin")).ok().as_deref(),
            Some(LOGO_V2),
            "{mode:?}"
        );
    }
}

#[tokio::test]
async fn main_changes_made_after_the_fork_survive_an_apply() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (_root, repo, wt) = fixture();
        std::fs::write(wt.join("w.txt"), "from the worktree\n").unwrap();
        commit_all(&wt, "worktree work");
        // main moves on after the fork; one new file has no final newline
        std::fs::write(repo.join("a.txt"), "a, changed on main\n").unwrap();
        std::fs::write(repo.join("m.txt"), "main only").unwrap();
        commit_all(&repo, "main work");
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{mode:?}: {out}");
        assert_eq!(read(&repo.join("w.txt")), "from the worktree\n", "{mode:?}");
        assert_eq!(
            read(&repo.join("a.txt")),
            "a, changed on main\n",
            "{mode:?}"
        );
        assert_eq!(read(&repo.join("m.txt")), "main only", "{mode:?}");
    }
}

#[tokio::test]
async fn merge_applies_a_newline_terminated_file_main_left_alone() {
    let (_root, repo, wt) = fixture();
    std::fs::write(wt.join("a.txt"), "b\n").unwrap();
    commit_all(&wt, "edit");
    let out = apply(&wt, ApplyMode::Merge).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(read(&repo.join("a.txt")), "b\n");
}

#[tokio::test]
async fn merge_keeps_a_whitespace_only_local_edit_as_a_conflict() {
    let (_root, repo, wt) = fixture();
    std::fs::write(wt.join("a.txt"), "b\n").unwrap();
    commit_all(&wt, "edit");
    // an uncommitted edit on main that only drops the final newline
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    let out = apply(&wt, ApplyMode::Merge).await;
    assert_eq!(out["status"], "conflicts", "{out}");
    assert_eq!(read(&repo.join("a.txt")), "a");
}

#[tokio::test]
async fn a_file_that_cannot_be_written_or_deleted_is_reported_failed() {
    let (_root, repo, wt) = fixture();
    std::fs::create_dir_all(wt.join("d")).unwrap();
    std::fs::write(wt.join("d").join("f.txt"), "new\n").unwrap();
    std::fs::remove_file(wt.join("a.txt")).unwrap();
    commit_all(&wt, "add d/f.txt, delete a.txt");
    // in main, `d` is a file (so d/f.txt cannot be written) and a.txt a folder (so it cannot be deleted as a file)
    std::fs::write(repo.join("d"), "a file").unwrap();
    std::fs::remove_file(repo.join("a.txt")).unwrap();
    std::fs::create_dir_all(repo.join("a.txt")).unwrap();
    std::fs::write(repo.join("a.txt").join("keep"), "x").unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "failed", "{out}");
    let mut failed: Vec<&str> = out["failed"]
        .as_array()
        .expect("failed list")
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    failed.sort_unstable();
    assert_eq!(failed, ["a.txt", "d/f.txt"], "{out}");
    assert_eq!(read(&repo.join("a.txt").join("keep")), "x");
}

#[tokio::test]
async fn a_standalone_clone_applies_to_the_repository_it_came_from() {
    let (root, repo) = main_repo();
    let clone = create_as(
        &repo,
        &root.path().join("clone"),
        Some(WorktreeType::Standalone),
    )
    .await;
    std::fs::write(clone.join("c.txt"), "from the clone\n").unwrap();
    commit_all(&clone, "clone work");
    // main moves on: the clone has not got this commit
    std::fs::write(repo.join("m.txt"), "main only\n").unwrap();
    commit_all(&repo, "main work");
    let out = apply(&clone, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(out["gitRoot"], repo.to_string_lossy().as_ref(), "{out}");
    assert_eq!(read(&repo.join("c.txt")), "from the clone\n");
    assert_eq!(read(&repo.join("m.txt")), "main only\n");
}

struct Quiet;

#[async_trait::async_trait]
impl WorktreeNotificationSender for Quiet {
    async fn send_worktree_status(&self, _status: WorktreeStatus) {}
}

/// A worktree of `repo` made the way the product makes one: a dirty copy of the main checkout.
async fn create(repo: &Path, dest: &Path) -> PathBuf {
    create_as(repo, dest, None).await
}

async fn create_as(repo: &Path, dest: &Path, worktree_type: Option<WorktreeType>) -> PathBuf {
    let req = CreateWorktreeRequest {
        session_id: format!("apply-{}", dest.display()),
        source_path: repo.to_string_lossy().into_owned(),
        worktree_path: Some(dest.to_string_lossy().into_owned()),
        copy_mode: WorktreeCopyMode::Dirty,
        git_ref: None,
        copy_ignored_in_background: false,
        ignored_skip_patterns: vec![],
        worktree_type,
        label: None,
        grove_worktree: None,
    };
    match create_worktree_streaming(&req, &Quiet).await {
        WorktreeStatus::Created { worktree_path, .. } => PathBuf::from(worktree_path),
        other => panic!("create: {other:?}"),
    }
}

#[tokio::test]
async fn main_edits_to_files_the_worktree_was_given_and_left_alone_survive() {
    for (mode, commit) in [
        (ApplyMode::Overwrite, false),
        (ApplyMode::Overwrite, true),
        (ApplyMode::Merge, false),
    ] {
        let (root, repo) = main_repo();
        // uncommitted in main when the worktree is made: an edit, a new file, a deletion
        std::fs::write(repo.join("a.txt"), "main 1\n").unwrap();
        std::fs::write(repo.join("u.txt"), "untracked 1\n").unwrap();
        std::fs::remove_file(repo.join("logo.bin")).unwrap();
        let wt = create(&repo, &root.path().join("wt")).await;
        std::fs::write(wt.join("y.txt"), "y\n").unwrap();
        if commit {
            commit_all(&wt, "everything, copied state included");
        }
        // main keeps working on the same files
        std::fs::write(repo.join("a.txt"), "main 2\n").unwrap();
        std::fs::write(repo.join("u.txt"), "untracked 2\n").unwrap();
        std::fs::write(repo.join("logo.bin"), LOGO_V2).unwrap();
        let out = apply(&wt, mode).await;
        let case = format!("{mode:?} commit={commit}");
        assert_eq!(out["status"], "success", "{case}: {out}");
        assert_eq!(read(&repo.join("y.txt")), "y\n", "{case}");
        assert_eq!(read(&repo.join("a.txt")), "main 2\n", "{case}");
        assert_eq!(read(&repo.join("u.txt")), "untracked 2\n", "{case}");
        assert_eq!(
            std::fs::read(repo.join("logo.bin")).ok().as_deref(),
            Some(LOGO_V2),
            "{case}"
        );
    }
}

#[tokio::test]
async fn an_amended_main_commit_is_not_undone() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), "m1\n").unwrap();
    commit_all(&repo, "m1");
    let wt = create(&repo, &root.path().join("wt")).await;
    std::fs::write(repo.join("a.txt"), "m1 amended\n").unwrap();
    git(&repo, &["commit", "-q", "-a", "--amend", "--no-edit"]);
    std::fs::write(wt.join("w.txt"), "w\n").unwrap();
    commit_all(&wt, "worktree work");
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(read(&repo.join("a.txt")), "m1 amended\n");
    assert_eq!(read(&repo.join("w.txt")), "w\n");
}

#[tokio::test]
async fn a_fork_of_a_worktree_still_applies_its_parents_uncommitted_work() {
    let (root, repo) = main_repo();
    let parent = create(&repo, &root.path().join("parent")).await;
    std::fs::write(parent.join("f.txt"), "from the parent\n").unwrap();
    std::fs::write(parent.join("a.txt"), "a, by the parent\n").unwrap();
    let req = CreateWorktreeFromWorktreeRequest {
        source_worktree_path: parent.to_string_lossy().into_owned(),
        new_session_id: format!("apply-fork-{}", root.path().display()),
        copy_mode: WorktreeCopyMode::Dirty,
        git_ref: None,
        worktree_type: None,
        label: None,
        grove_worktree: None,
        cancellation_token: None,
        resolved_dest_path: None,
    };
    let fork = create_worktree_from_worktree_sync(&req)
        .await
        .expect("fork");
    let fork = PathBuf::from(fork.worktree_path);
    std::fs::write(fork.join("g.txt"), "from the fork\n").unwrap();
    let out = apply(&fork, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(read(&repo.join("f.txt")), "from the parent\n");
    assert_eq!(read(&repo.join("a.txt")), "a, by the parent\n");
    assert_eq!(read(&repo.join("g.txt")), "from the fork\n");
}

#[tokio::test]
async fn without_a_start_record_overwrite_keeps_a_main_edit_as_a_conflict() {
    let (_root, repo, wt) = fixture();
    std::fs::write(wt.join("a.txt"), "worktree\n").unwrap();
    std::fs::write(repo.join("a.txt"), "main\n").unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "conflicts", "{out}");
    assert_eq!(read(&repo.join("a.txt")), "main\n");
}

#[tokio::test]
async fn a_dirty_diff_that_cannot_be_read_fails_the_apply() {
    let (_root, _repo, wt) = fixture();
    std::fs::write(wt.join("a.txt"), "uncommitted\n").unwrap();
    let out = std::process::Command::new("git")
        .current_dir(&wt)
        .args(["rev-parse", "--git-dir"])
        .output()
        .expect("git");
    let git_dir = wt.join(String::from_utf8_lossy(&out.stdout).trim());
    std::fs::write(git_dir.join("index"), "not an index").unwrap();
    let req = ApplyWorktreeRequest {
        session_id: "s".to_owned(),
        worktree_path: wt.to_string_lossy().into_owned(),
        mode: ApplyMode::Overwrite,
    };
    let result = apply_worktree(&req).await;
    assert!(
        result.is_err(),
        "{:?}",
        result.map(|r| serde_json::to_value(r).ok())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_retargeted_link_is_applied_as_a_link_not_written_through() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (_root, repo, wt) = fixture_with(|repo| {
            std::fs::write(repo.join("v1.txt"), "one\n").unwrap();
            std::fs::write(repo.join("v2.txt"), "two\n").unwrap();
            std::os::unix::fs::symlink("v1.txt", repo.join("current")).unwrap();
            commit_all(repo, "links");
        });
        std::fs::remove_file(wt.join("current")).unwrap();
        std::os::unix::fs::symlink("v2.txt", wt.join("current")).unwrap();
        commit_all(&wt, "retarget");
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{mode:?}: {out}");
        assert_eq!(
            std::fs::read_link(repo.join("current")).ok(),
            Some(PathBuf::from("v2.txt")),
            "{mode:?}"
        );
        assert_eq!(read(&repo.join("v1.txt")), "one\n", "{mode:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_dangling_link_is_applied_as_a_link_not_as_a_delete() {
    let (_root, repo, wt) = fixture();
    std::fs::remove_file(wt.join("a.txt")).unwrap();
    std::os::unix::fs::symlink("missing", wt.join("a.txt")).unwrap();
    commit_all(&wt, "a.txt becomes a dangling link");
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(
        std::fs::read_link(repo.join("a.txt")).ok(),
        Some(PathBuf::from("missing"))
    );
}

/// A worktree made the way a subagent with `isolation: worktree` gets one: the bare builder, dirty copy.
#[tokio::test]
async fn a_subagent_worktree_applies_an_edit_to_a_file_it_was_given() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), "main, uncommitted\n").unwrap();
    let wt = create_subagent(&repo, &root.path().join("subagent-1")).await;
    assert_eq!(read(&wt.join("a.txt")), "main, uncommitted\n");
    std::fs::write(
        wt.join("a.txt"),
        "main, uncommitted\nand the subagent's line\n",
    )
    .unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(
        read(&repo.join("a.txt")),
        "main, uncommitted\nand the subagent's line\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_folder_in_main_is_not_written_through() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (root, repo, wt) = fixture();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("d")).unwrap();
        std::fs::create_dir(wt.join("d")).unwrap();
        std::fs::write(wt.join("d").join("f.txt"), "planted\n").unwrap();
        commit_all(&wt, "d is a real folder here");
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "failed", "{mode:?}: {out}");
        assert!(
            !outside.join("f.txt").exists(),
            "{mode:?}: written through the link"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_pointing_out_of_the_checkout_is_not_made() {
    for target in ["../outside", "/etc"] {
        let (root, repo, wt) = fixture();
        std::fs::create_dir(root.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(target, wt.join("l")).unwrap();
        commit_all(&wt, "a link out");
        let out = apply(&wt, ApplyMode::Overwrite).await;
        assert_eq!(out["status"], "failed", "{target}: {out}");
        assert!(
            std::fs::symlink_metadata(repo.join("l")).is_err(),
            "{target}: link made"
        );
    }
}

#[tokio::test]
async fn a_forged_source_marker_is_refused() {
    let (root, repo) = main_repo();
    let clone = create_as(
        &repo,
        &root.path().join("clone"),
        Some(WorktreeType::Standalone),
    )
    .await;
    // another checkout with the same history, as a clone can arrange by fetching it
    let other = root.path().join("other");
    git(
        root.path(),
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    std::fs::write(
        clone.join(".git").join("fuigo-worktree-source"),
        other.to_string_lossy().as_bytes(),
    )
    .unwrap();
    std::fs::write(clone.join("c.txt"), "from the clone\n").unwrap();
    commit_all(&clone, "clone work");
    let req = ApplyWorktreeRequest {
        session_id: "s".to_owned(),
        worktree_path: clone.to_string_lossy().into_owned(),
        mode: ApplyMode::Overwrite,
    };
    let result = apply_worktree(&req).await;
    assert!(
        result.is_err(),
        "{:?}",
        result.map(|r| serde_json::to_value(r).ok())
    );
    assert!(!other.join("c.txt").exists());
}

/// A linked worktree of a standalone clone applies to the clone, so it starts from the clone's state, not
/// from the clone's own record of what it took from the repository it came from.
#[tokio::test]
async fn a_worktree_of_a_clone_does_not_take_the_clones_record() {
    let (root, repo) = main_repo();
    let clone = create_as(
        &repo,
        &root.path().join("clone"),
        Some(WorktreeType::Standalone),
    )
    .await;
    std::fs::write(clone.join("a.txt"), "clone 1\n").unwrap();
    let wt = create_as(&clone, &root.path().join("wt"), Some(WorktreeType::Linked)).await;
    std::fs::write(clone.join("a.txt"), "clone 2\n").unwrap();
    std::fs::write(wt.join("y.txt"), "y\n").unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(read(&clone.join("y.txt")), "y\n");
    assert_eq!(read(&clone.join("a.txt")), "clone 2\n");
}

/// `core.autocrlf=true` checks files out with CRLF while their blobs hold LF: a file main never touched still
/// matches its blob.
#[tokio::test]
async fn crlf_checkouts_compare_as_git_stores_them() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (_root, repo, wt) = fixture_with(|repo| {
            git(repo, &["config", "core.autocrlf", "true"]);
            std::fs::remove_file(repo.join("a.txt")).unwrap();
            git(repo, &["checkout", "--", "a.txt"]);
        });
        assert_eq!(read(&repo.join("a.txt")), "a\r\n");
        std::fs::write(wt.join("a.txt"), "a\r\nmore\r\n").unwrap();
        commit_all(&wt, "worktree edit");
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{mode:?}: {out}");
        assert_eq!(read(&repo.join("a.txt")), "a\r\nmore\r\n", "{mode:?}");
    }
}

/// The bare builder, as the subagent path calls it.
async fn create_subagent(repo: &Path, dest: &Path) -> PathBuf {
    let (source, to) = (repo.to_path_buf(), dest.to_path_buf());
    tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::WorktreeBuilder::new(&source, &to)
            .working_tree_mode(fuigo_fast_worktree::WorkingTreeMode::PreserveWorkingTree)
            .creation_mode(fuigo_fast_worktree::CreationMode::Linked)
            .worktree_kind(fuigo_fast_worktree::WorktreeKind::Subagent)
            .create()
    })
    .await
    .unwrap()
    .expect("subagent worktree")
    .worktree_path
}

/// A subagent's worktree is snapshotted and removed when it ends, and rebuilt on resume: what it was given is still
/// told apart from its own work.
#[tokio::test]
async fn a_rehydrated_subagent_worktree_applies_only_its_own_work() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), "main, uncommitted\n").unwrap();
    std::fs::write(repo.join("u.txt"), "untracked 1\n").unwrap();
    let wt = create_subagent(&repo, &root.path().join("subagent-2")).await;
    std::fs::write(
        wt.join("a.txt"),
        "main, uncommitted\nand the subagent's line\n",
    )
    .unwrap();
    std::fs::write(wt.join("n.txt"), "new\n").unwrap();
    let ref_name = "refs/fuigo/subagents/apply-1";
    super::snapshot_and_remove_subagent_worktree(&wt, &repo, ref_name)
        .await
        .expect("snapshot");
    std::fs::write(repo.join("u.txt"), "untracked 2\n").unwrap();
    let wt = super::rehydrate_subagent_worktree(&wt, &repo, ref_name, None)
        .await
        .expect("rehydrate");
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(
        read(&repo.join("a.txt")),
        "main, uncommitted\nand the subagent's line\n"
    );
    assert_eq!(read(&repo.join("n.txt")), "new\n");
    assert_eq!(read(&repo.join("u.txt")), "untracked 2\n");
}

/// The worktree's `.git` file is writable from inside it: pointed at a git directory whose common directory is another
/// repository's, it must not redirect the apply there.
#[tokio::test]
async fn a_forged_git_file_is_refused() {
    let (root, repo) = main_repo();
    let wt = create(&repo, &root.path().join("wt")).await;
    let other = root.path().join("other");
    git(
        root.path(),
        &[
            "clone",
            "-q",
            repo.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    let forged = wt.join("forged");
    std::fs::create_dir(&forged).unwrap();
    std::fs::copy(other.join(".git").join("index"), forged.join("index")).unwrap();
    std::fs::copy(other.join(".git").join("HEAD"), forged.join("HEAD")).unwrap();
    std::fs::write(
        forged.join("commondir"),
        other.join(".git").to_str().unwrap(),
    )
    .unwrap();
    std::fs::write(forged.join("gitdir"), wt.join(".git").to_str().unwrap()).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", forged.display())).unwrap();
    std::fs::write(wt.join("c.txt"), "from the worktree\n").unwrap();
    let req = ApplyWorktreeRequest {
        session_id: "s".to_owned(),
        worktree_path: wt.to_string_lossy().into_owned(),
        mode: ApplyMode::Overwrite,
    };
    let result = apply_worktree(&req).await;
    assert!(
        result.is_err(),
        "{:?}",
        result.map(|r| serde_json::to_value(r).ok())
    );
    assert!(!other.join("c.txt").exists());
}

async fn fork(parent: &Path, copy_mode: WorktreeCopyMode, git_ref: Option<&str>) -> PathBuf {
    let req = CreateWorktreeFromWorktreeRequest {
        source_worktree_path: parent.to_string_lossy().into_owned(),
        new_session_id: format!("apply-fork-{}", parent.display()),
        copy_mode,
        git_ref: git_ref.map(str::to_owned),
        worktree_type: None,
        label: None,
        grove_worktree: None,
        cancellation_token: None,
        resolved_dest_path: None,
    };
    let made = create_worktree_from_worktree_sync(&req).await;
    PathBuf::from(made.expect("fork").worktree_path)
}

async fn apply_error(worktree: &Path) -> String {
    let req = ApplyWorktreeRequest {
        session_id: "s".to_owned(),
        worktree_path: worktree.to_string_lossy().into_owned(),
        mode: ApplyMode::Overwrite,
    };
    match apply_worktree(&req).await {
        Ok(out) => panic!("applied: {}", serde_json::to_string(&out).unwrap()),
        Err(e) => format!("{e:#}"),
    }
}

/// Plain `git worktree add`, with the start recorded as for a `WorktreeCreate` hook's worktree.
fn plain_worktree(source: &Path, dest: &Path) {
    git(
        source,
        &["worktree", "add", "-q", "--detach", dest.to_str().unwrap()],
    );
    record_start(source, dest);
}

fn record_start(source: &Path, worktree: &Path) {
    record_start_state(
        worktree,
        StartState::MadeFrom {
            source,
            dirty: true,
        },
    );
}

fn start_record_of(worktree: &Path) -> serde_json::Value {
    let repo = git2::Repository::open(worktree).unwrap();
    serde_json::from_str(&read(&repo.path().join("fuigo-apply-start"))).unwrap()
}

const USER_EDIT: &str = "a\nthe user's uncommitted line\n";

fn assert_users_edit_is_a_conflict(out: &serde_json::Value, repo: &Path) {
    assert_eq!(read(&repo.join("a.txt")), USER_EDIT, "{out}");
    assert_eq!(out["status"], "conflicts", "{out}");
    assert_eq!(out["conflicts"][0]["path"], "a.txt", "{out}");
}

/// A session worktree was given main's uncommitted edit; a clean worktree made from it was not.
#[tokio::test]
async fn a_clean_fork_does_not_claim_the_edit_its_parent_was_given() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), USER_EDIT).unwrap();
    let parent = create(&repo, &root.path().join("parent")).await;
    let wt = fork(&parent, WorktreeCopyMode::Clean, None).await;
    assert_eq!(read(&wt.join("a.txt")), "a\n");
    std::fs::write(wt.join("a.txt"), "a\nfork edit\n").unwrap();
    assert_users_edit_is_a_conflict(&apply(&wt, ApplyMode::Merge).await, &repo);
}

#[tokio::test]
async fn a_hook_worktree_does_not_claim_the_edit_its_session_was_given() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), USER_EDIT).unwrap();
    let parent = create(&repo, &root.path().join("parent")).await;
    let wt = root.path().join("hooked");
    plain_worktree(&parent, &wt);
    std::fs::write(wt.join("a.txt"), "a\nhook worktree edit\n").unwrap();
    assert_users_edit_is_a_conflict(&apply(&wt, ApplyMode::Merge).await, &repo);
}

#[tokio::test]
async fn a_fork_at_a_ref_does_not_write_the_refs_version_over_a_main_edit() {
    let (root, repo) = main_repo();
    git(&repo, &["checkout", "-q", "-b", "feat"]);
    std::fs::write(repo.join("a.txt"), "a\nfeat commit\n").unwrap();
    commit_all(&repo, "feat");
    git(&repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("a.txt"), USER_EDIT).unwrap();
    let parent = create(&repo, &root.path().join("parent")).await;
    let wt = fork(&parent, WorktreeCopyMode::Clean, Some("feat")).await;
    std::fs::write(wt.join("n.txt"), "n\n").unwrap();
    let out = apply(&wt, ApplyMode::Merge).await;
    assert_users_edit_is_a_conflict(&out, &repo);
    assert_eq!(read(&repo.join("n.txt")), "n\n");
}

/// The other side of the three above: a dirty fork holds what its parent was given, so it keeps that record.
#[tokio::test]
async fn a_dirty_fork_leaves_the_files_its_parent_was_given_alone() {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), "main 1\n").unwrap();
    std::fs::write(repo.join("u.txt"), "untracked 1\n").unwrap();
    std::fs::remove_file(repo.join("logo.bin")).unwrap();
    let parent = create(&repo, &root.path().join("parent")).await;
    let wt = fork(&parent, WorktreeCopyMode::Dirty, None).await;
    std::fs::write(wt.join("y.txt"), "y\n").unwrap();
    std::fs::write(repo.join("a.txt"), "main 2\n").unwrap();
    std::fs::write(repo.join("u.txt"), "untracked 2\n").unwrap();
    std::fs::write(repo.join("logo.bin"), LOGO_V2).unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert_eq!(out["status"], "success", "{out}");
    assert_eq!(read(&repo.join("y.txt")), "y\n");
    assert_eq!(read(&repo.join("a.txt")), "main 2\n");
    assert_eq!(read(&repo.join("u.txt")), "untracked 2\n");
    assert!(repo.join("logo.bin").exists());
}

/// Git lists `d/x` as deleted when `d` became a file; looking for it there must not cost the worktree its record.
#[tokio::test]
async fn a_folder_that_became_a_file_is_recorded() {
    let (root, repo) = main_repo();
    std::fs::create_dir(repo.join("d")).unwrap();
    std::fs::write(repo.join("d/x"), "x\n").unwrap();
    commit_all(&repo, "d");
    let wt = root.path().join("wt");
    plain_worktree(&repo, &wt);
    std::fs::remove_dir_all(wt.join("d")).unwrap();
    std::fs::write(wt.join("d"), "file\n").unwrap();
    record_start(&repo, &wt);
    let record = start_record_of(&wt);
    assert_eq!(
        record["files"].get("d/x"),
        Some(&serde_json::Value::Null),
        "{record}"
    );
    assert!(record["files"]["d"].is_array(), "{record}");
}

/// Apply does not replace a folder in main: it says so, and what else is in the folder stays.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_replaced_by_a_file_or_a_link_is_reported_failed() {
    for link in [false, true] {
        let (root, repo) = main_repo();
        std::fs::create_dir(repo.join("d")).unwrap();
        std::fs::write(repo.join("d/x"), "x\n").unwrap();
        commit_all(&repo, "d");
        let wt = create(&repo, &root.path().join("wt")).await;
        std::fs::write(repo.join("d/untracked"), "the user's\n").unwrap();
        std::fs::remove_dir_all(wt.join("d")).unwrap();
        if link {
            std::os::unix::fs::symlink("a.txt", wt.join("d")).unwrap();
        } else {
            std::fs::write(wt.join("d"), "file\n").unwrap();
        }
        let out = apply(&wt, ApplyMode::Overwrite).await;
        assert_eq!(out["status"], "failed", "link={link}: {out}");
        assert_eq!(out["failed"][0]["path"], "d", "link={link}: {out}");
        assert_eq!(read(&repo.join("d/untracked")), "the user's\n");
    }
}

/// `/proj/.git` points at the bare `/proj/.bare`: `/proj` is no checkout, so nothing is written there.
#[tokio::test]
async fn a_bare_main_repository_is_refused() {
    let (root, repo) = main_repo();
    let proj = root.path().join("proj");
    std::fs::create_dir(&proj).unwrap();
    let (bare, wt) = (proj.join(".bare"), proj.join("one"));
    let (from, to) = (repo.to_str().unwrap(), bare.to_str().unwrap());
    git(root.path(), &["clone", "-q", "--bare", from, to]);
    std::fs::write(proj.join(".git"), "gitdir: ./.bare\n").unwrap();
    plain_worktree(&bare, &wt);
    std::fs::write(wt.join("y.txt"), "y\n").unwrap();
    let error = apply_error(&wt).await;
    assert!(error.contains("bare"), "{error}");
    assert!(!proj.join("y.txt").exists());
}

/// Without its marker a clone looks like a main checkout, and applying it to itself would report success.
#[tokio::test]
async fn a_checkout_is_not_applied_to_itself() {
    let (root, repo) = main_repo();
    let dest = root.path().join("clone");
    let clone = create_as(&repo, &dest, Some(WorktreeType::Standalone)).await;
    std::fs::write(clone.join("y.txt"), "y\n").unwrap();
    std::fs::remove_file(clone.join(".git/fuigo-worktree-source")).unwrap();
    let error = apply_error(&clone).await;
    assert!(error.contains("not a worktree"), "{error}");
    assert!(!repo.join("y.txt").exists());
}

/// A rebuilt registry records a standalone clone as its own source.
#[tokio::test]
async fn a_clone_whose_source_the_registry_lost_is_refused_with_the_reason() {
    let (root, repo) = main_repo();
    let dest = root.path().join("clone");
    let clone = create_as(&repo, &dest, Some(WorktreeType::Standalone)).await;
    let db = super::open_db().unwrap();
    let mut row = db.get(&clone.to_string_lossy()).unwrap().expect("row");
    row.source_repo = row.path.clone();
    db.register(&row).unwrap();
    let error = apply_error(&clone).await;
    assert!(error.contains("registry"), "{error}");
}

/// Files above the size that is hashed in pieces get the id git gives them, whatever filter is configured.
#[tokio::test]
async fn a_large_file_is_recorded_with_the_id_git_gives_it() {
    let names = ["plain", "f.bin", "f.txt", "f.eol", "f.id", "f.idbin"];
    let content = format!("$Id: old $\r\n{}", "a line\r\n".repeat(1_200_000));
    let binary = format!("\0{content}");
    for autocrlf in ["false", "true", "input"] {
        let (root, repo) = main_repo();
        git(&repo, &["config", "core.autocrlf", autocrlf]);
        let wt = root.path().join("wt");
        plain_worktree(&repo, &wt);
        std::fs::write(
            wt.join(".gitattributes"),
            "*.bin -text\n*.txt text\n*.eol eol=crlf\n*.id ident\n*.idbin -text ident\n",
        )
        .unwrap();
        for name in names {
            std::fs::write(wt.join(name), &content).unwrap();
        }
        std::fs::write(wt.join("f.nul"), &binary).unwrap();
        record_start(&repo, &wt);
        let record = start_record_of(&wt);
        for name in names.into_iter().chain(["f.nul"]) {
            let out = std::process::Command::new("git")
                .current_dir(&wt)
                .args(["hash-object", name])
                .output()
                .unwrap();
            let id = String::from_utf8(out.stdout).unwrap();
            let recorded = &record["files"][name][0];
            assert_eq!(recorded, id.trim(), "autocrlf={autocrlf} {name}");
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn recording_a_large_untracked_file_does_not_read_it_into_memory() {
    let peak_kb = || -> u64 {
        let status = read(Path::new("/proc/self/status"));
        let line = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    for autocrlf in ["false", "true"] {
        let (root, repo) = main_repo();
        git(&repo, &["config", "core.autocrlf", autocrlf]);
        let wt = root.path().join("wt");
        plain_worktree(&repo, &wt);
        // starts with a carriage return, as nearly every large binary file holds one
        std::fs::write(wt.join("data.bin"), "\r").unwrap();
        let file = std::fs::File::options()
            .write(true)
            .open(wt.join("data.bin"))
            .unwrap();
        file.set_len(600 << 20).unwrap();
        let before = peak_kb();
        record_start(&repo, &wt);
        // The kernel only estimates VmHWM: a second reading can be slightly lower.
        let grew = peak_kb().saturating_sub(before) / 1024;
        assert!(start_record_of(&wt)["files"]["data.bin"].is_array());
        assert!(
            grew < 200,
            "autocrlf={autocrlf}: a 600 MB file took {grew} MB"
        );
    }
}

/// What the `restore` command of the entry for `path` in `saved` prints, `None` when `path` was not saved.
fn restored(out: &serde_json::Value, repo: &Path, path: &str) -> Option<Vec<u8>> {
    let mut saved = out["saved"].as_array()?.iter();
    let entry = saved.find(|s| s["path"] == path)?;
    let shown = std::process::Command::new("sh")
        .current_dir(repo)
        .args(["-c", entry["restore"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(shown.status.success(), "{entry}: {shown:?}");
    Some(shown.stdout)
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// Main with the user's uncommitted edit, and a session worktree that was given it and undid it with git.
async fn undone_edit() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (root, repo) = main_repo();
    std::fs::write(repo.join("a.txt"), USER_EDIT).unwrap();
    let wt = create(&repo, &root.path().join("wt")).await;
    assert_eq!(read(&wt.join("a.txt")), USER_EDIT);
    git(&wt, &["checkout", "-q", "--", "a.txt"]);
    (root, repo, wt)
}

#[tokio::test]
async fn an_edit_the_worktree_was_given_and_undid_is_saved_before_it_is_replaced() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        for delete in [false, true] {
            let (_root, repo, wt) = undone_edit().await;
            if delete {
                std::fs::remove_file(wt.join("a.txt")).unwrap();
            } else {
                std::fs::write(wt.join("a.txt"), "a\nagent edit\n").unwrap();
            }
            let out = apply(&wt, mode).await;
            let case = format!("{mode:?} delete={delete}: {out}");
            if mode == ApplyMode::Merge {
                assert_eq!(out["status"], "conflicts", "{case}");
                assert_eq!(read(&repo.join("a.txt")), USER_EDIT, "{case}");
                assert!(out.get("saved").is_none(), "{case}");
                continue;
            }
            assert_eq!(out["status"], "success", "{case}");
            assert_eq!(repo.join("a.txt").exists(), !delete, "{case}");
            git(&repo, &["gc", "-q", "--prune=now"]);
            assert_eq!(
                restored(&out, &repo, "a.txt").as_deref(),
                Some(USER_EDIT.as_bytes()),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn nothing_is_saved_when_main_has_nothing_uncommitted() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (root, repo) = main_repo();
        let wt = create(&repo, &root.path().join("wt")).await;
        std::fs::write(wt.join("a.txt"), "a\nagent edit\n").unwrap();
        std::fs::remove_file(wt.join("logo.bin")).unwrap();
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{out}");
        assert!(out.get("saved").is_none(), "{out}");
        assert_eq!(git_out(&repo, &["for-each-ref", "refs/fuigo"]), "");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn saving_needs_no_identity_signs_nothing_and_runs_no_hook_or_filter() {
    use std::os::unix::fs::PermissionsExt;
    let (root, repo, wt) = undone_edit().await;
    std::fs::write(wt.join("a.txt"), "a\nagent edit\n").unwrap();
    let (hooks, ran) = (root.path().join("hooks"), root.path().join("ran"));
    std::fs::create_dir(&hooks).unwrap();
    let script = format!("#!/bin/sh\necho \"$0\" >> '{}'\nexit 1\n", ran.display());
    for hook in [
        "pre-commit",
        "post-commit",
        "reference-transaction",
        "clean",
    ] {
        std::fs::write(hooks.join(hook), &script).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(hooks.join(hook), mode).unwrap();
    }
    std::fs::write(repo.join(".git/info/attributes"), "* filter=x\n").unwrap();
    for (key, value) in [
        ("user.name", ""),
        ("user.email", ""),
        ("user.useConfigOnly", "true"),
        ("commit.gpgsign", "true"),
        ("gpg.program", "/bin/false"),
        ("core.logAllRefUpdates", "always"),
        ("filter.x.clean", hooks.join("clean").to_str().unwrap()),
        ("core.hooksPath", hooks.to_str().unwrap()),
    ] {
        git(&repo, &["config", key, value]);
    }
    let out = apply(&wt, ApplyMode::Overwrite).await;
    assert!(!ran.exists(), "ran {}", read(&ran));
    assert_eq!(out["status"], "success", "{out}");
    let kept = restored(&out, &repo, "a.txt");
    assert_eq!(kept.as_deref(), Some(USER_EDIT.as_bytes()), "{out}");
}

#[tokio::test]
async fn when_saving_fails_the_file_is_not_changed() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        for delete in [false, true] {
            let (_root, repo, wt) = undone_edit().await;
            if delete {
                std::fs::remove_file(wt.join("a.txt")).unwrap();
            } else {
                std::fs::write(wt.join("a.txt"), "a\nagent edit\n").unwrap();
            }
            std::fs::write(wt.join("n.txt"), "n\n").unwrap();
            // no ref can be made below this one; a command in a linked worktree can make it, as refs are shared
            git(&repo, &["update-ref", "refs/fuigo/apply-saved", "HEAD"]);
            let out = apply(&wt, mode).await;
            assert_eq!(read(&repo.join("a.txt")), USER_EDIT, "{out}");
            assert_eq!(read(&repo.join("n.txt")), "n\n", "{out}");
            assert!(out.get("saved").is_none(), "{out}");
            let files = out["files"].as_array().unwrap();
            assert!(files.iter().all(|f| f["path"] != "a.txt"), "{out}");
            if mode == ApplyMode::Merge {
                assert_eq!(out["status"], "conflicts", "{out}");
                continue;
            }
            assert_eq!(out["status"], "failed", "{out}");
            assert_eq!(out["failed"][0]["path"], "a.txt", "{out}");
            let error = out["failed"][0]["error"].as_str().unwrap();
            assert!(error.contains("could not be saved"), "{out}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_restore_command_holds_no_file_name() {
    let (root, repo) = main_repo();
    let name = "a \"b\" & 'c'.txt";
    std::fs::write(repo.join(name), USER_EDIT).unwrap();
    let wt = create(&repo, &root.path().join("wt")).await;
    std::fs::write(wt.join(name), "a\nagent edit\n").unwrap();
    let out = apply(&wt, ApplyMode::Overwrite).await;
    let command = out["saved"][0]["restore"].as_str().unwrap();
    let id = command.strip_prefix("git cat-file blob ");
    let plain = id.is_some_and(|id| id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(plain, "{command}");
    git(&repo, &["gc", "-q", "--prune=now"]);
    let kept = restored(&out, &repo, name);
    assert_eq!(kept.as_deref(), Some(USER_EDIT.as_bytes()), "{out}");
}

#[cfg(unix)]
#[test]
fn a_named_pipe_in_the_worktree_is_reported_failed() {
    let (done, result) = std::sync::mpsc::channel();
    // its own thread and runtime: an apply stuck reading the pipe could not be cancelled
    std::thread::spawn(move || {
        let run = async {
            let (root, repo) = main_repo();
            let wt = create(&repo, &root.path().join("wt")).await;
            std::fs::remove_file(wt.join("a.txt")).unwrap();
            let pipe = std::process::Command::new("mkfifo")
                .arg(wt.join("a.txt"))
                .status();
            assert!(pipe.unwrap().success());
            let out = apply(&wt, ApplyMode::Overwrite).await;
            (out, read(&repo.join("a.txt")))
        };
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let _ = done.send(runtime.enable_all().build().unwrap().block_on(run));
    });
    let (out, main) = result
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("apply did not answer");
    assert_eq!(out["status"], "failed", "{out}");
    assert_eq!(out["failed"][0]["path"], "a.txt", "{out}");
    assert_eq!(main, "a\n", "{out}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_changed_file_whose_name_is_not_utf8_is_reported_failed() {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::OsStr::from_bytes(b"n\xff.txt");
    for commit in [false, true] {
        let (root, repo) = main_repo();
        let wt = create(&repo, &root.path().join("wt")).await;
        std::fs::write(wt.join(name), "new\n").unwrap();
        if commit {
            commit_all(&wt, "agent");
        }
        let out = apply(&wt, ApplyMode::Overwrite).await;
        assert_eq!(out["status"], "failed", "{out}");
        assert_eq!(out["failed"].as_array().unwrap().len(), 1, "{out}");
        let error = out["failed"][0]["error"].as_str().unwrap();
        assert!(error.contains("not UTF-8"), "{out}");
        assert!(!repo.join(name).exists(), "{out}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_new_executable_file_arrives_executable() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (root, repo) = main_repo();
        let wt = create(&repo, &root.path().join("wt")).await;
        for name in ["run.sh", "plain.txt"] {
            std::fs::write(wt.join(name), "#!/bin/sh\n").unwrap();
        }
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(wt.join("run.sh"), executable).unwrap();
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "success", "{out}");
        let bits = |name: &str| {
            let meta = std::fs::metadata(repo.join(name)).unwrap();
            meta.permissions().mode() & 0o111
        };
        assert_ne!(bits("run.sh"), 0, "{out}");
        assert_eq!(bits("plain.txt"), 0, "{out}");
    }
}

/// Apply cannot put a file where main has a folder, so it must not empty that folder either.
#[tokio::test]
async fn a_folder_the_worktree_replaced_keeps_its_files_in_main() {
    for mode in [ApplyMode::Overwrite, ApplyMode::Merge] {
        let (root, repo) = main_repo();
        std::fs::create_dir(repo.join("d")).unwrap();
        std::fs::write(repo.join("d/x"), "x\n").unwrap();
        commit_all(&repo, "d");
        std::fs::write(repo.join("d/x"), USER_EDIT).unwrap();
        let wt = create(&repo, &root.path().join("wt")).await;
        std::fs::remove_dir_all(wt.join("d")).unwrap();
        std::fs::write(wt.join("d"), "file\n").unwrap();
        let out = apply(&wt, mode).await;
        assert_eq!(out["status"], "failed", "{out}");
        assert_eq!(out["files"].as_array().unwrap().len(), 0, "{out}");
        assert_eq!(read(&repo.join("d/x")), USER_EDIT, "{out}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn saving_a_large_file_does_not_read_it_into_memory() {
    let peak_kb = || -> u64 {
        let status = read(Path::new("/proc/self/status"));
        let line = status.lines().find(|l| l.starts_with("VmHWM")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    {
        let mode = ApplyMode::Overwrite;
        let (root, repo) = main_repo();
        let wt = root.path().join("wt");
        plain_worktree(&repo, &wt);
        for dir in [&repo, &wt] {
            std::fs::write(dir.join("data.bin"), "\r").unwrap();
            let file = std::fs::File::options()
                .write(true)
                .open(dir.join("data.bin"))
                .unwrap();
            file.set_len(600 << 20).unwrap();
        }
        record_start(&repo, &wt);
        std::fs::write(wt.join("data.bin"), "small\n").unwrap();
        let before = peak_kb();
        let out = apply(&wt, mode).await;
        // The kernel only estimates VmHWM: a second reading can be slightly lower.
        let grew = peak_kb().saturating_sub(before) / 1024;
        assert!(grew < 200, "{mode:?}: a 600 MB file took {grew} MB");
        assert_eq!(out["status"], "success", "{out}");
        assert_eq!(read(&repo.join("data.bin")), "small\n", "{out}");
        let list = ["for-each-ref", "--format=%(refname)", "refs/fuigo"];
        let object = format!("{}:data.bin", git_out(&repo, &list).trim());
        let size = git_out(&repo, &["cat-file", "-s", &object]);
        assert_eq!(size.trim(), (600u64 << 20).to_string(), "{out}");
    }
}

/// Apply never destroys content: whatever any file in main held before is afterwards at its path, in main's HEAD, or
/// in `saved`, whatever main's state was and whatever happened in the worktree.
#[cfg(unix)]
mod nothing_is_lost {
    use super::*;
    use fuigo_fast_worktree::start_record::{Entry, read_entry};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use std::collections::BTreeMap;

    const SEED: u64 = 54;
    const TASKS: u64 = 8;
    const REPOS_PER_TASK: u64 = 25;
    const PATHS_PER_REPO: usize = 12;

    #[derive(Default)]
    struct Tally {
        cases: usize,
        replaced: usize,
        saved: [usize; 2],
        lost: Vec<String>,
        /// Uncommitted content of main's that a merge did not leave in place.
        overwritten: Vec<String>,
    }

    fn clear(path: &Path) {
        if path.is_dir() && !path.is_symlink() {
            std::fs::remove_dir_all(path).unwrap();
        } else if path.is_symlink() || path.exists() {
            std::fs::remove_file(path).unwrap();
        }
    }

    fn put(path: &Path, content: &str) {
        clear(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn link(path: &Path, target: &str) {
        clear(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, path).unwrap();
    }

    fn chmod_x(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        if path.is_file() && !path.is_symlink() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn text(rng: &mut StdRng, who: &str) -> String {
        format!("{who} {}\r\n\0", rng.random::<u64>())
    }

    /// Every file and link in the checkout at `dir`.
    fn contents(dir: &Path) -> BTreeMap<String, Entry> {
        let mut found = BTreeMap::new();
        let mut folders = vec![dir.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for item in std::fs::read_dir(&folder).unwrap() {
                let path = item.unwrap().path();
                if path.ends_with(".git") {
                    continue;
                }
                if path.is_dir() && !path.is_symlink() {
                    folders.push(path);
                    continue;
                }
                let rel = path.strip_prefix(dir).unwrap().to_str().unwrap();
                found.insert(rel.to_owned(), read_entry(&path).unwrap().unwrap());
            }
        }
        found
    }

    fn in_head(repo: &git2::Repository, path: &str, entry: &Entry) -> bool {
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let Ok(at) = tree.get_path(Path::new(path)) else {
            return false;
        };
        at.to_object(repo).unwrap().as_blob().is_some_and(|blob| {
            blob.content() == entry.bytes && (at.filemode() == 0o120000) == entry.link
        })
    }

    /// One to three things an agent may do at `rel` in its worktree.
    fn work_at(rng: &mut StdRng, wt: &Path, rel: &str) -> String {
        let path = wt.join(rel);
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(wt)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output();
            out.unwrap().status.success()
        };
        let mut done = String::new();
        for _ in 0..rng.random_range(1..=3) {
            let step = match rng.random_range(0..10) {
                0..=2 => {
                    put(&path, &text(rng, "agent"));
                    "edit"
                }
                3..=4 => {
                    if !run(&["checkout", "-q", "--", rel]) {
                        clear(&path);
                    }
                    "undo"
                }
                5 => {
                    clear(&path);
                    "delete"
                }
                6 => {
                    clear(&path);
                    put(&path.join("x"), &text(rng, "agent"));
                    "folder"
                }
                7 => {
                    link(&path, "../a.txt");
                    "link"
                }
                8 => {
                    chmod_x(&path);
                    "chmod"
                }
                _ => {
                    run(&["add", "-A", "--", rel]);
                    run(&["commit", "-q", "-m", "agent"]);
                    "commit"
                }
            };
            done = format!("{done} {step}");
        }
        done
    }

    /// Commits something at each path of `repo`, then leaves main's uncommitted state there; returns the states.
    fn set_up_main(rng: &mut StdRng, repo: &Path, rels: &[String]) -> Vec<&'static str> {
        let states = [
            "clean",
            "edited",
            "untracked",
            "staged",
            "staged and edited",
            "absent",
            "folder",
            "executable",
            "link",
            "file over folder",
        ];
        let states: Vec<_> = rels
            .iter()
            .map(|_| states[rng.random_range(0..states.len())])
            .collect();
        for (rel, state) in rels.iter().zip(&states) {
            let path = repo.join(rel);
            match *state {
                "untracked" | "absent" => {}
                "folder" | "file over folder" => {
                    put(&path.join("x"), &text(rng, "head"));
                    put(&path.join("y"), &text(rng, "head"));
                }
                "link" => link(&path, "../a.txt"),
                _ => put(&path, &text(rng, "head")),
            }
        }
        commit_all(repo, "paths");
        for (rel, state) in rels.iter().zip(&states) {
            let path = repo.join(rel);
            match *state {
                "clean" | "absent" => {}
                "folder" => put(&path.join("x"), &text(rng, "user")),
                "link" => link(&path, "../logo.bin"),
                _ => put(&path, &text(rng, "user")),
            }
            if state.starts_with("staged") {
                git(repo, &["add", "--", rel]);
            }
            if *state == "staged and edited" {
                put(&path, &text(rng, "user"));
            }
            if *state == "executable" {
                chmod_x(&path);
            }
        }
        states
    }

    /// What apply must leave alone in main's repository: its refs, HEAD and index.
    fn git_state(repo: &Path) -> (String, String, Vec<u8>) {
        let refs = git_out(repo, &["for-each-ref"]);
        let refs: Vec<_> = refs
            .lines()
            .filter(|line| !line.contains("refs/fuigo/apply-saved/"))
            .collect();
        let index = std::fs::read(repo.join(".git/index")).unwrap();
        (refs.join("\n"), read(&repo.join(".git/HEAD")), index)
    }

    async fn one_repository(seed: u64, tally: &mut Tally) {
        let rng = &mut StdRng::seed_from_u64(seed);
        let (root, repo) = main_repo();
        // names with a space and a quote
        let rels: Vec<String> = (0..PATHS_PER_REPO).map(|i| format!("it's {i}/f")).collect();
        let states = set_up_main(rng, &repo, &rels);
        let mut wt = root.path().join("wt");
        if rng.random_bool(0.15) {
            // made by plain git: no start record
            let to = wt.to_str().unwrap();
            git(&repo, &["worktree", "add", "-q", "--detach", to]);
        } else {
            wt = create(&repo, &wt).await;
        }
        let mut history: Vec<String> = Vec::new();
        for rel in &rels {
            history.push(work_at(rng, &wt, rel));
        }
        let forked = match rng.random_range(0..3) {
            0 => None,
            1 => Some(WorktreeCopyMode::Dirty),
            _ => Some(WorktreeCopyMode::Clean),
        };
        if let Some(copy_mode) = forked {
            wt = fork(&wt, copy_mode, None).await;
            for (rel, history) in rels.iter().zip(&mut history) {
                *history = format!("{history} fork{}", work_at(rng, &wt, rel));
            }
        }
        for rel in &rels {
            if rng.random_bool(0.2) {
                put(&repo.join(rel), &text(rng, "user later"));
            }
        }
        let mode = [ApplyMode::Overwrite, ApplyMode::Merge][rng.random_range(0..2)];

        let before = contents(&repo);
        let state = git_state(&repo);
        let out = apply(&wt, mode).await;
        assert!(
            state == git_state(&repo),
            "seed {seed}: index, HEAD or refs changed"
        );

        let opened = git2::Repository::open(&repo).unwrap();
        for (path, entry) in &before {
            let now = read_entry(&repo.join(path)).ok().flatten();
            let on_disk = now.as_ref() == Some(entry);
            let committed = in_head(&opened, path, entry);
            let saved = restored(&out, &repo, path);
            tally.replaced += usize::from(!on_disk);
            if let Some(saved) = &saved {
                tally.saved[mode as usize] += 1;
                assert!(!committed, "seed {seed}: saved what HEAD has: {path}");
                assert_eq!(saved, &entry.bytes, "seed {seed}: {path}");
            }
            if mode == ApplyMode::Merge && !on_disk && !committed {
                tally.overwritten.push(format!("seed {seed} {path}"));
            }
            if !on_disk && !committed && saved.is_none() {
                let at = rels.iter().position(|rel| path.starts_with(rel.as_str()));
                let (main, wt) = at.map_or(("", ""), |i| (states[i], history[i].as_str()));
                tally.lost.push(format!(
                    "seed {seed} {mode:?} {path}: main {main}, worktree:{wt}"
                ));
            }
        }
        let refs = git_out(&repo, &["for-each-ref", "refs/fuigo/apply-saved"]);
        let any_saved = out.get("saved").is_some();
        assert_eq!(refs.lines().count(), usize::from(any_saved), "{out}");
        tally.cases += rels.len();
        if forked.is_some() {
            std::fs::remove_dir_all(&wt).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn whatever_main_held_and_whatever_the_worktree_did() {
        let tasks: Vec<_> = (0..TASKS)
            .map(|task| {
                tokio::spawn(async move {
                    let mut tally = Tally::default();
                    for i in 0..REPOS_PER_TASK {
                        one_repository(SEED * 1000 + task * REPOS_PER_TASK + i, &mut tally).await;
                    }
                    tally
                })
            })
            .collect();
        let mut all = Tally::default();
        for task in tasks {
            let tally = task.await.unwrap();
            all.cases += tally.cases;
            all.replaced += tally.replaced;
            all.saved[0] += tally.saved[0];
            all.saved[1] += tally.saved[1];
            all.lost.extend(tally.lost);
            all.overwritten.extend(tally.overwritten);
        }
        println!(
            "{} cases, {} contents replaced, saved {:?} (overwrite, merge), {} lost, \
             {} uncommitted replaced by merge",
            all.cases,
            all.replaced,
            all.saved,
            all.lost.len(),
            all.overwritten.len()
        );
        assert!(
            all.lost.is_empty(),
            "{} cases, {} contents lost, such as:\n{}",
            all.cases,
            all.lost.len(),
            all.lost[..all.lost.len().min(20)].join("\n")
        );
        assert!(all.cases >= 2000);
        assert!(
            all.overwritten.is_empty(),
            "merge replaced uncommitted content, such as:\n{}",
            all.overwritten[..all.overwritten.len().min(20)].join("\n")
        );
        // a merge replaces only what HEAD has, so it has nothing to save
        assert!(all.saved[0] > 100 && all.saved[1] == 0, "{:?}", all.saved);
    }
}
