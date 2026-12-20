//! Integration tests using the public API only.
//!
//! OS-event delivery tests were removed (flaky by construction). Registry
//! sharing remains: it locks watcher identity and stats, not event timing.

use fuigo_fsnotify::FsConfig;
use serial_test::serial;
use tempfile::TempDir;

#[tokio::test(flavor = "current_thread")]
#[serial]
async fn shared_dedupes_by_directory() {
    use std::sync::Arc;

    let temp = TempDir::new().unwrap();
    let path = temp.path().to_path_buf();

    // First call creates the watcher; subsequent calls for the same canonical
    // directory hand back clones of the *same* source rather than opening a
    // new OS watch. Skip gracefully where the OS denies watches (CI limits).
    let Ok(a) = fuigo_fsnotify::shared(path.clone(), FsConfig::default()) else {
        eprintln!("skipping: OS watcher unavailable (resource limit?)");
        return;
    };
    let before = fuigo_fsnotify::stats();
    let b = fuigo_fsnotify::shared(path.clone(), FsConfig::default()).unwrap();
    assert!(Arc::ptr_eq(&a, &b), "same dir must share one watcher");
    assert_eq!(
        Arc::strong_count(&a),
        2,
        "second shared() must clone the existing source, not create a new one"
    );

    // The reuse must be counted as a cache hit (no new OS watcher created).
    let after = fuigo_fsnotify::stats();
    assert_eq!(
        after.reused_total - before.reused_total,
        1,
        "reuse must increment reused_total"
    );
    assert_eq!(
        after.created_total, before.created_total,
        "reuse must not create a new watcher"
    );
    assert!(after.live_watchers >= 1, "the shared watcher must be live");

    // A different directory gets its own independent watcher (a real miss).
    let other = TempDir::new().unwrap();
    let c = fuigo_fsnotify::shared(other.path().to_path_buf(), FsConfig::default()).unwrap();
    assert!(!Arc::ptr_eq(&a, &c), "different dirs must not share");
    assert_eq!(
        fuigo_fsnotify::stats().created_total - after.created_total,
        1,
        "a new directory must create a new watcher"
    );

    // Once the last sharer drops, the registry entry is reclaimed and a later
    // request rebuilds a fresh source (exercises the recreate-after-drop path).
    drop(a);
    drop(b);
    let d = fuigo_fsnotify::shared(path, FsConfig::default()).unwrap();
    assert_eq!(
        Arc::strong_count(&d),
        1,
        "after all sharers drop, shared() must build a new source"
    );
}

/// L-211: a git-only source never stands in for a full watcher on the same directory (and the reverse), and it holds far fewer OS watches.
#[tokio::test(flavor = "current_thread")]
#[serial]
async fn git_only_source_is_not_shared_with_a_full_watcher() {
    use std::sync::Arc;

    let temp = TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join(".git/refs/heads")).unwrap();
    std::fs::write(temp.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    for i in 0..30 {
        std::fs::create_dir_all(temp.path().join(format!("pkg{i}/src"))).unwrap();
    }
    let Ok(full) = fuigo_fsnotify::shared(temp.path().to_path_buf(), FsConfig::default()) else {
        eprintln!("skipping: OS watcher unavailable (resource limit?)");
        return;
    };
    let mut git_only_config = FsConfig::default();
    git_only_config.git_only = true;
    let git_only =
        fuigo_fsnotify::shared(temp.path().to_path_buf(), git_only_config.clone()).unwrap();
    assert!(
        !Arc::ptr_eq(&full, &git_only),
        "a git-only source must not be handed to a file-event caller"
    );
    assert!(
        git_only.os_watch_count() <= 8,
        "got {}",
        git_only.os_watch_count()
    );
    assert!(full.os_watch_count() > git_only.os_watch_count());
    let again = fuigo_fsnotify::shared(temp.path().to_path_buf(), git_only_config).unwrap();
    assert!(
        Arc::ptr_eq(&git_only, &again),
        "git-only callers still share one source"
    );
}
