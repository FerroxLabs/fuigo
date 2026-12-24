use super::*;
use crate::auto_update::STALE_TMP_AGE;
use std::time::Duration;

fn make_all_stale(dir: &Path) {
    let old = std::time::SystemTime::now() - (STALE_TMP_AGE + Duration::from_secs(60));
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn executable_is_in_use_detects_this_test_process() {
    let exe = std::env::current_exe().expect("current_exe");
    assert!(
        executable_is_in_use(&exe),
        "process table must see {}",
        exe.display()
    );
}

#[test]
fn executable_is_in_use_is_false_for_missing_binary() {
    assert!(!executable_is_in_use(Path::new("/no/such/fuigo-binary")));
}

#[cfg(unix)]
#[test]
fn executable_is_in_use_matches_hardlink() {
    let exe = std::env::current_exe().expect("current_exe");
    let link = exe.with_file_name(format!(
        "{}.hardlink-{}",
        exe.file_name().unwrap().to_string_lossy(),
        std::process::id()
    ));
    std::fs::hard_link(&exe, &link).expect("hardlink next to current_exe");
    let seen = executable_is_in_use(&link);
    let _ = std::fs::remove_file(&link);
    assert!(
        seen,
        "inode of {} must match {}",
        link.display(),
        exe.display()
    );
}

#[tokio::test]
async fn cleanup_keeps_an_older_binary_marked_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for v in ["0.1.140", "0.1.141", "0.1.142", "0.1.143", "0.1.144"] {
        std::fs::write(d.join(format!("fuigo-{v}-macos-aarch64")), v).unwrap();
    }
    std::fs::write(d.join("fuigo-0.1.145-macos-aarch64"), "current").unwrap();
    make_all_stale(d);

    let live = d.join("fuigo-0.1.140-macos-aarch64");
    cleanup_old_downloads_with(d, "fuigo", "0.1.145", |path| path == live).await;

    assert!(d.join("fuigo-0.1.145-macos-aarch64").exists(), "current");
    assert!(d.join("fuigo-0.1.144-macos-aarch64").exists(), "N-1");
    assert!(live.exists(), "in-use");
    assert!(!d.join("fuigo-0.1.143-macos-aarch64").exists(), "idle");
}

/// A killed updater leaves a `.tmp` staging dir (see `staging_path`); it is swept once stale and kept while fresh.
#[tokio::test]
async fn cleanup_sweeps_a_stale_tmp_staging_dir_and_keeps_a_fresh_one() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let stale = d.join("fuigo-0.1.145-macos-aarch64.4242-1.tmp");
    let fresh = d.join("fuigo-0.1.145-macos-aarch64.4242-2.tmp");
    for s in [&stale, &fresh] {
        std::fs::create_dir(s).unwrap();
        std::fs::write(s.join("fuigo-0.1.145-macos-aarch64"), "partial").unwrap();
    }
    let old = std::time::SystemTime::now() - (STALE_TMP_AGE + Duration::from_secs(60));
    std::fs::File::open(&stale)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();

    cleanup_old_downloads_with(d, "fuigo", "0.1.145", |_| false).await;

    assert!(!stale.exists(), "stale staging dir is removed");
    assert!(fresh.exists(), "in-progress staging dir is kept");
}

/// Only names the updater generates are swept: a stale directory the user keeps that merely contains `.tmp` survives.
#[tokio::test]
async fn cleanup_keeps_a_stale_dir_the_updater_did_not_name() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let theirs = d.join("fuigo-notes.tmp-backup");
    std::fs::create_dir(&theirs).unwrap();
    std::fs::write(theirs.join("keep.txt"), "mine").unwrap();
    let old = std::time::SystemTime::now() - (STALE_TMP_AGE + Duration::from_secs(60));
    std::fs::File::open(&theirs)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();

    cleanup_old_downloads_with(d, "fuigo", "0.1.145", |_| false).await;

    assert!(theirs.join("keep.txt").exists());
}

#[test]
fn updater_temp_names_are_recognised() {
    for yes in [
        "fuigo-0.1.145-linux-x64.4242-1.tmp",
        "fuigo-0.1.145-linux-x64.4242-17.sha256.tmp",
        "fuigo-0.1.145-linux-x64.4242-3.sha256sums.tmp",
    ] {
        assert!(is_updater_temp_name(yes), "{yes}");
    }
    for no in [
        "fuigo-notes.tmp-backup",
        "fuigo-x.tmp",
        "fuigo-1.2.3.tmp",
        "fuigo-a-b.tmp",
        "fuigo-1.4242-1",
    ] {
        assert!(!is_updater_temp_name(no), "{no}");
    }
}
