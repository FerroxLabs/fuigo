//! u35 t1: with a judge that refuses a folder, fast-worktree starts no git there. The judge is process-global, so the
//! test refuses only a directory unique to this process and puts an allow-all judge back when it finishes.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::checkout::{git_command_judged, git_reset_hard_command};

fn refused_root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::temp_dir().join(format!("fuigo-t1-fw-untrusted-{}", std::process::id()))
    })
}

fn judge(dir: &Path) -> bool {
    !dir.starts_with(refused_root())
}

/// The judge is process-global: the tests here hold this lock while theirs is installed (u35 t3: one test restoring
/// allow-all while the other still relied on its refusing judge made the first flaky).
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct RestoreAllowAll;

impl Drop for RestoreAllowAll {
    fn drop(&mut self) {
        fuigo_tty_utils::install_repo_exec_judge(|_| true);
    }
}

#[test]
fn an_untrusted_folder_gets_no_git() {
    let untrusted = refused_root().join("repo");
    std::fs::create_dir_all(&untrusted).unwrap();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fuigo_tty_utils::install_repo_exec_judge(judge);
    let _restore = RestoreAllowAll;

    assert!(git_command_judged(&untrusted).is_err());
    let err = git_reset_hard_command(&untrusted, None).unwrap_err();
    assert!(err.to_string().contains("not a trusted folder"), "{err}");
    assert!(super::worktree_add_no_checkout(&untrusted, "dest", "HEAD").is_err());
    assert!(crate::sync::collect_source_dirty_state(&untrusted).is_err());

    let trusted = tempfile::tempdir().unwrap();
    assert!(git_command_judged(trusted.path()).is_ok());
}

/// u35 t2 (Grok 2): a worktree whose claimed source repository is refused is refused; the operation is not retried
/// as git in the run directory.
#[test]
fn a_refused_source_is_not_retried_in_the_run_dir() {
    let source = refused_root().join("source");
    std::fs::create_dir_all(source.join(".git").join("worktrees").join("wt")).unwrap();
    let trusted = tempfile::tempdir().unwrap();
    std::fs::write(
        trusted.path().join(".git"),
        format!(
            "gitdir: {}\n",
            source.join(".git").join("worktrees").join("wt").display()
        ),
    )
    .unwrap();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fuigo_tty_utils::install_repo_exec_judge(judge);
    let _restore = RestoreAllowAll;
    assert!(
        git_command_judged(trusted.path()).is_err(),
        "the source decides; no retry in the run dir"
    );
}

/// An untrusted source gets no worktree from the snapshot fast paths either (each injected here as "taken"): the
/// refusal comes before any strategy is tried, not only before the copy fallbacks.
#[cfg(target_os = "linux")]
#[test]
fn an_untrusted_source_gets_no_snapshot_worktree() {
    use crate::worktree::execute::{set_inject_btrfs_some, set_inject_overlay_some};

    struct NoInjection;
    impl Drop for NoInjection {
        fn drop(&mut self) {
            set_inject_overlay_some(false);
            set_inject_btrfs_some(false);
        }
    }

    fuigo_test_utils::require_git!();
    let source = refused_root().join("snapshot-source");
    std::fs::create_dir_all(&source).unwrap();
    fuigo_test_utils::git::init_git_repo(&source);
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fuigo_tty_utils::install_repo_exec_judge(judge);
    let _restore = RestoreAllowAll;
    let _no_injection = NoInjection;

    for inject in [set_inject_overlay_some, set_inject_btrfs_some] {
        inject(true);
        let dest = tempfile::tempdir().unwrap();
        let plan = crate::worktree::plan::WorktreePlan {
            source: source.clone(),
            dest: dest.path().join("wt"),
            git_ref: "HEAD".to_string(),
            parallelism: 1,
            channel_buffer: 16,
            working_tree: crate::WorkingTreeMode::PreserveWorkingTree,
            ignored_files: crate::IgnoredFilesMode::Skip,
            ignored_parallelism: 1,
            creation_mode: crate::CreationMode::Standalone,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            btrfs_delegate: None,
            worktree_id: crate::worktree::plan::worktree_id_from_path(&dest.path().join("wt")),
            nfs: None,
        };
        let error = crate::worktree::execute::execute_create_worktree(plan)
            .expect_err("an untrusted source must get no snapshot worktree");
        assert!(
            error.to_string().contains("not a trusted folder"),
            "{error:#}"
        );
        set_inject_overlay_some(false);
        set_inject_btrfs_some(false);
    }
}

/// A standalone worktree with a surviving repository can still be judged "delete" while untrusted: a file that only the
/// repository's filter would call unchanged must keep it, and the filter must not run.
#[cfg(unix)]
#[test]
fn an_untrusted_standalone_worktree_is_judged_without_its_filters() {
    use super::safety::{KeepReason, Safety, safe_to_delete_worktree};
    use fuigo_test_utils::git::run_git;

    let root = refused_root().join("standalone-filters");
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    crate::test_support::seed_source(&source, "");
    let worktree = root.join("clone");
    run_git(
        &root,
        &[
            "clone",
            "--branch",
            "main",
            root.join("remote.git").to_str().unwrap(),
            worktree.to_str().unwrap(),
        ],
    );
    let ran = root.join("the-filter-ran");
    let clean = format!("cat >/dev/null; touch {}; echo one", ran.display());
    run_git(&worktree, &["config", "filter.conv.clean", &clean]);
    std::fs::write(worktree.join(".git/info/attributes"), "*.txt filter=conv\n").unwrap();
    // The filter turns any content into the committed "one", so only it can call this file unchanged.
    let changed = worktree.join("tracked.txt");
    std::fs::write(&changed, "two\n").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&changed)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fuigo_tty_utils::install_repo_exec_judge(judge);
    let _restore = RestoreAllowAll;

    assert_eq!(
        safe_to_delete_worktree(&worktree, Some(&source)),
        Safety::Keep(KeepReason::Dirty)
    );
    assert!(
        !ran.exists(),
        "the gate ran a filter of an untrusted repository"
    );
}

/// The delete gate compares files in-process, where a content filter the repository configures is a command too.
#[cfg(unix)]
#[test]
fn an_untrusted_worktree_is_judged_without_its_filters() {
    use super::safety::{KeepReason, Safety, safe_to_delete_worktree};
    use fuigo_test_utils::git::run_git;

    let root = refused_root().join("filters");
    let source = root.join("source");
    std::fs::create_dir_all(&source).unwrap();
    crate::test_support::seed_source(&source, "");
    let worktree = crate::test_support::add_worktree(&source, &root.join("wt"));
    let ran = root.join("the-filter-ran");
    let clean = format!("touch {}; cat", ran.display());
    run_git(&source, &["config", "filter.conv.clean", &clean]);
    std::fs::write(source.join(".git/info/attributes"), "*.txt filter=conv\n").unwrap();
    // A changed file time is what makes the gate read the file again.
    std::fs::File::options()
        .write(true)
        .open(worktree.join("tracked.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    fuigo_tty_utils::install_repo_exec_judge(judge);
    let _restore = RestoreAllowAll;

    assert_eq!(
        safe_to_delete_worktree(&worktree, None),
        Safety::Keep(KeepReason::CheckFailed)
    );
    assert!(
        !ran.exists(),
        "the gate ran a filter of an untrusted repository"
    );
}
