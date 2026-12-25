//! Folder trust holds for the in-process status scan whatever the cached repo state: a repo first opened by a
//! baseline read, and a folder untrusted after a scan, both run no repository filter.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::actor::HunkTrackerActor;
use crate::handle::HunkTrackerHandle;
use crate::types::TrackingMode;

/// Set once the revocable fixture is untrusted again.
static REVOKED: AtomicBool = AtomicBool::new(false);

/// Refuses every path containing `untrusted-fixture` (as the judge in `tests.rs` does, so the two can race freely),
/// except `revocable-fixture`, which is trusted until [`REVOKED`] is set.
fn trust_judge(dir: &Path) -> bool {
    let dir = dir.to_string_lossy();
    if dir.contains("revocable-fixture") {
        return !REVOKED.load(Ordering::SeqCst);
    }
    !dir.contains("untrusted-fixture")
}

fn git(dir: &Path, args: &[&str]) -> String {
    fuigo_test_utils::git::run_git(dir, args)
}

/// A repo whose `*.txt` clean filter touches a marker file, with a tracked file whose stat differs from the index.
/// Returns `(temp dir, marker path, tracked file)`.
fn filter_repo(prefix: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let dir = temp.path().to_path_buf();
    git(&dir, &["init"]);
    git(&dir, &["config", "user.name", "Test User"]);
    git(&dir, &["config", "user.email", "test@test.com"]);
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    std::fs::write(dir.join(".gitattributes"), "*.txt filter=probe\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "init"]);
    let marker = dir.join("..").join(format!(
        "{}-marker",
        dir.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_file(&marker);
    // git runs a filter through `sh`, which reads a backslash as an escape
    let clean = format!(
        "touch {}; cat",
        marker.display().to_string().replace('\\', "/")
    );
    git(&dir, &["config", "filter.probe.clean", &clean]);
    std::fs::write(&file, "two\n").unwrap(); // same size: only a content compare (the filter) can tell
    (temp, marker, file)
}

fn spawn_agent_only(dir: &Path) -> HunkTrackerHandle {
    fuigo_tty_utils::install_repo_exec_judge(trust_judge);
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    HunkTrackerActor::spawn(
        "test-session".to_string(),
        dir.to_path_buf(),
        event_tx,
        TrackingMode::AgentOnly,
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Ask for a status refresh and wait until the actor has finished it (query round-trips are the barrier).
async fn refresh(handle: &HunkTrackerHandle) {
    handle.refresh_git_dirty_cache();
    let _ = handle.get_all_hunks().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = handle.get_all_hunks().await;
}

/// The agent's write opens the repo through the baseline read (caching it as discovered); the refresh after it
/// must still ask folder trust.
async fn agent_write_then_refresh(dir: &Path, file: &Path) -> HunkTrackerHandle {
    let handle = spawn_agent_only(dir);
    handle.record_agent_write(file.to_path_buf(), "two\n".to_string(), 0, None, false);
    let _ = handle.get_all_hunks().await;
    refresh(&handle).await;
    handle
}

#[tokio::test]
async fn test_untrusted_refresh_after_agent_write_runs_no_repo_filter() {
    let (temp, marker, file) = filter_repo("untrusted-fixture-agent-");
    let _handle = agent_write_then_refresh(temp.path(), &file).await;
    assert!(
        !marker.exists(),
        "a repo opened by a baseline read must not run its filter in an untrusted folder"
    );
}

#[tokio::test]
async fn test_trusted_refresh_after_agent_write_runs_filter() {
    let (temp, marker, file) = filter_repo("trusted-fixture-agent-");
    let _handle = agent_write_then_refresh(temp.path(), &file).await;
    assert!(
        marker.exists(),
        "control: a trusted folder's status scan reaches the filter, so the untrusted test is not vacuous"
    );
    let _ = std::fs::remove_file(&marker);
}

/// A refused scan says nothing about git state, so it must not read as "clean": a file the agent created in an
/// untrusted folder stays in review across a baseline refresh (a commit or `git add` in the user's own terminal).
#[tokio::test]
async fn test_refused_scan_keeps_agent_created_file_in_review() {
    let (temp, _marker, _file) = filter_repo("untrusted-fixture-created-");
    let handle = spawn_agent_only(temp.path());
    let created = temp.path().join("new.rs");
    std::fs::write(&created, "fn new() {}\n").unwrap();
    handle.record_agent_write(created.clone(), "fn new() {}\n".to_string(), 0, None, true);
    assert!(
        !handle.get_all_hunks().await.is_empty(),
        "precondition: the created file is in review"
    );

    handle.refresh_all_baselines();
    let _ = handle.get_all_hunks().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !handle.get_all_hunks().await.is_empty(),
        "a refused status scan must not drop the agent-created file from review"
    );
}

#[tokio::test]
async fn test_refresh_after_untrust_runs_no_repo_filter() {
    let (temp, marker, file) = filter_repo("untrusted-fixture-revocable-fixture-");
    let handle = spawn_agent_only(temp.path());
    handle.record_agent_write(file.clone(), "two\n".to_string(), 0, None, false);

    // Trusted: the scan runs the filter. Re-install the judge each try: the one in `tests.rs` refuses this path.
    for _ in 0..3 {
        fuigo_tty_utils::install_repo_exec_judge(trust_judge);
        refresh(&handle).await;
        if marker.exists() {
            break;
        }
    }
    assert!(
        marker.exists(),
        "control: the trusted scan reaches the filter"
    );
    std::fs::remove_file(&marker).unwrap();

    // Untrusted now (both judges refuse this path): the same, already discovered repo runs nothing.
    REVOKED.store(true, Ordering::SeqCst);
    std::fs::write(&file, "six\n").unwrap();
    refresh(&handle).await;
    assert!(
        !marker.exists(),
        "after the folder is untrusted the in-process scan must not run the repo's filter"
    );
}
