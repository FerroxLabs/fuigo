use super::*;

#[test]
fn test_tmp_download_path_is_unique_per_version_and_per_attempt() {
    // The old `with_extension("tmp")` collapsed every 0.1.x versioned name onto a single `grok-0.1.tmp`
    // The helper must keep distinct versions distinct AND make repeated attempts (same process, e.g. concurrent tokio tasks) unique.
    let dest_181 = std::path::Path::new("/home/u/.fuigo/downloads/grok-0.1.181-linux-x86_64");
    let dest_182 = std::path::Path::new("/home/u/.fuigo/downloads/grok-0.1.182-linux-x86_64");

    let a = tmp_download_path(dest_181);
    let b = tmp_download_path(dest_182);
    assert_ne!(a, b, "different versions must not share a temp file");

    let a2 = tmp_download_path(dest_181);
    assert_ne!(
        a, a2,
        "two attempts for the same dest must not share a temp file"
    );

    let name = a.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        name.starts_with("grok-0.1.181-linux-x86_64."),
        "full versioned name must be preserved: {name}"
    );
    assert!(
        name.ends_with(".tmp") && name.contains(&std::process::id().to_string()),
        "temp name must embed the PID and end in .tmp (cleanup sweeps *.tmp*): {name}"
    );
    assert_eq!(
        a.parent(),
        std::path::Path::new("/home/u/.fuigo/downloads").into(),
        "temp file must stay in the destination directory for atomic rename"
    );
}
#[test]
fn test_needs_update_invalid_versions() {
    assert_eq!(
        needs_update("not-a-version", "0.1.141", "stable", false),
        None
    );
    assert_eq!(needs_update("0.1.141", "garbage", "stable", false), None);
}
#[test]
fn test_needs_update_enterprise_channel_behaves_like_stable() {
    // Enterprise uses the same conservative pre-release rules as stable.
    // Same version: no update.
    assert_eq!(
        needs_update("0.1.206", "0.1.206", "enterprise", false),
        Some(false)
    );
    // Newer stable: update.
    assert_eq!(
        needs_update("0.1.205", "0.1.206", "enterprise", false),
        Some(true)
    );
    // Older stable: no downgrade (allow_downgrade=false).
    assert_eq!(
        needs_update("0.1.207", "0.1.206", "enterprise", false),
        Some(false)
    );
    // Pre-release candidate rejected on enterprise channel.
    assert_eq!(
        needs_update("0.1.205", "0.1.206-alpha.1", "enterprise", false),
        Some(false)
    );
    // Current pre-release on enterprise forces upgrade (even to equal base).
    assert_eq!(
        needs_update("0.1.206-alpha.3", "0.1.206", "enterprise", false),
        Some(true)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_creates_new_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("binary-v1");
    std::fs::write(&target, "v1").unwrap();

    let link = dir.path().join("fuigo");
    // No existing symlink, so the swap should create one
    atomic_symlink_swap(&target, &link).await.unwrap();

    assert!(link.is_symlink());
    assert_eq!(std::fs::read_link(&link).unwrap(), target);
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v1");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_replaces_existing() {
    let dir = tempfile::tempdir().unwrap();

    let target_v1 = dir.path().join("binary-v1");
    std::fs::write(&target_v1, "v1").unwrap();
    let target_v2 = dir.path().join("binary-v2");
    std::fs::write(&target_v2, "v2").unwrap();

    let link = dir.path().join("fuigo");
    // Set up initial symlink to v1.
    std::os::unix::fs::symlink(&target_v1, &link).unwrap();
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v1");

    atomic_symlink_swap(&target_v2, &link).await.unwrap();

    assert!(link.is_symlink());
    assert_eq!(std::fs::read_link(&link).unwrap(), target_v2);
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v2");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_preserves_old_target() {
    let dir = tempfile::tempdir().unwrap();

    let target_v1 = dir.path().join("binary-v1");
    std::fs::write(&target_v1, "v1-content").unwrap();
    let target_v2 = dir.path().join("binary-v2");
    std::fs::write(&target_v2, "v2-content").unwrap();

    let link = dir.path().join("fuigo");
    std::os::unix::fs::symlink(&target_v1, &link).unwrap();

    atomic_symlink_swap(&target_v2, &link).await.unwrap();

    // The old target file must still exist on disk; that is the key property that prevents SIGKILL on macOS
    // Running processes that have binary-v1 mmap'd can continue to page-fault from it
    assert!(target_v1.exists(), "old binary must not be deleted");
    assert_eq!(std::fs::read_to_string(&target_v1).unwrap(), "v1-content");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_no_intermediate_missing_state() {
    // Verify that the link path always exists during the swap
    // We can't truly test atomicity without threads, but we can at least verify the path exists before and after
    let dir = tempfile::tempdir().unwrap();

    let target_v1 = dir.path().join("binary-v1");
    std::fs::write(&target_v1, "v1").unwrap();
    let target_v2 = dir.path().join("binary-v2");
    std::fs::write(&target_v2, "v2").unwrap();

    let link = dir.path().join("fuigo");
    std::os::unix::fs::symlink(&target_v1, &link).unwrap();
    assert!(link.exists(), "link should exist before swap");

    atomic_symlink_swap(&target_v2, &link).await.unwrap();
    assert!(link.exists(), "link should exist after swap");

    let tmp_link = link.with_extension("tmp-link");
    assert!(!tmp_link.exists(), "temp link should be cleaned up");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_replaces_regular_file() {
    // If the canonical path is a regular file (from an old non-symlink installation), the swap should still work by replacing it
    let dir = tempfile::tempdir().unwrap();

    let target = dir.path().join("binary-v2");
    std::fs::write(&target, "v2").unwrap();

    let link = dir.path().join("fuigo");
    // Simulate an old installation where fuigo is a regular file.
    std::fs::write(&link, "old-binary").unwrap();

    atomic_symlink_swap(&target, &link).await.unwrap();

    assert!(link.is_symlink());
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v2");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_succeeds_despite_leftover_tmp_link() {
    // A leftover .tmp-link from a crashed swap must not block a new swap: each swap uses its own unique temp name, so nothing collides
    let dir = tempfile::tempdir().unwrap();

    let target_v1 = dir.path().join("binary-v1");
    std::fs::write(&target_v1, "v1").unwrap();
    let target_v2 = dir.path().join("binary-v2");
    std::fs::write(&target_v2, "v2").unwrap();

    let link = dir.path().join("fuigo");
    std::os::unix::fs::symlink(&target_v1, &link).unwrap();
    std::os::unix::fs::symlink(&target_v1, link.with_extension("tmp-link")).unwrap();

    atomic_symlink_swap(&target_v2, &link).await.unwrap();

    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v2");
}

#[cfg(unix)]
fn managed_layout() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    let downloads = dir.path().join("downloads");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&downloads).unwrap();
    (dir, bin, downloads)
}

#[test]
fn test_installer_manages_bin_entrypoints_gate() {
    assert!(installer_manages_bin_entrypoints("internal"));
    assert!(installer_manages_bin_entrypoints("gh-release"));
    assert!(!installer_manages_bin_entrypoints("npm"));
    assert!(!installer_manages_bin_entrypoints("unknown"));
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_repoints_diverged_agent() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(downloads.join("grok-0.2.101-macos-aarch64"), "new").unwrap();
    std::fs::write(downloads.join("grok-0.1.199-macos-aarch64"), "old").unwrap();

    std::os::unix::fs::symlink("../downloads/grok-0.2.101-macos-aarch64", bin.join("fuigo"))
        .unwrap();
    std::os::unix::fs::symlink("../downloads/grok-0.1.199-macos-aarch64", bin.join("agent"))
        .unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert_eq!(
        std::fs::read_link(bin.join("agent")).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.2.101-macos-aarch64"),
    );
    assert_eq!(std::fs::read_to_string(bin.join("agent")).unwrap(), "new");
    assert!(downloads.join("grok-0.1.199-macos-aarch64").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_heals_legacy_unversioned_agent() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(downloads.join("grok-0.2.101-macos-aarch64"), "new").unwrap();
    std::fs::write(downloads.join("fuigo-macos-aarch64"), "legacy").unwrap();

    std::os::unix::fs::symlink("../downloads/grok-0.2.101-macos-aarch64", bin.join("fuigo"))
        .unwrap();
    std::os::unix::fs::symlink("../downloads/fuigo-macos-aarch64", bin.join("agent")).unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert_eq!(
        std::fs::read_link(bin.join("agent")).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.2.101-macos-aarch64"),
    );
    assert_eq!(std::fs::read_to_string(bin.join("agent")).unwrap(), "new");
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_creates_missing_agent() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(downloads.join("grok-0.2.101-macos-aarch64"), "new").unwrap();
    std::os::unix::fs::symlink("../downloads/grok-0.2.101-macos-aarch64", bin.join("fuigo"))
        .unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert!(bin.join("agent").is_symlink());
    assert_eq!(std::fs::read_to_string(bin.join("agent")).unwrap(), "new");
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_noop_when_consistent() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(downloads.join("grok-0.2.101-macos-aarch64"), "new").unwrap();
    let target = "../downloads/grok-0.2.101-macos-aarch64";
    std::os::unix::fs::symlink(target, bin.join("fuigo")).unwrap();
    std::os::unix::fs::symlink(target, bin.join("agent")).unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert_eq!(
        std::fs::read_link(bin.join("agent")).unwrap(),
        std::path::PathBuf::from(target),
    );
    let leftovers = std::fs::read_dir(&bin)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp-link"))
        .count();
    assert_eq!(leftovers, 0, "no temp links from a no-op reconcile");
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_skips_when_fuigo_dangling() {
    let (_dir, bin, downloads) = managed_layout();
    std::os::unix::fs::symlink("../downloads/grok-0.2.101-macos-aarch64", bin.join("fuigo"))
        .unwrap();
    std::fs::write(downloads.join("grok-0.1.199-macos-aarch64"), "old").unwrap();
    std::os::unix::fs::symlink("../downloads/grok-0.1.199-macos-aarch64", bin.join("agent"))
        .unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert_eq!(
        std::fs::read_link(bin.join("agent")).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.1.199-macos-aarch64"),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_skips_when_fuigo_not_symlink() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(bin.join("fuigo"), "copy-binary").unwrap();
    std::fs::write(downloads.join("grok-0.1.199-macos-aarch64"), "old").unwrap();
    std::os::unix::fs::symlink("../downloads/grok-0.1.199-macos-aarch64", bin.join("agent"))
        .unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert_eq!(
        std::fs::read_link(bin.join("agent")).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.1.199-macos-aarch64"),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_sweep_stale_tmp_links_removes_stale_keeps_fresh_and_active() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("binary-v1");
    std::fs::write(&target, "v1").unwrap();
    let link = dir.path().join("fuigo");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    // Old- and new-style leftover temp links.
    let leftover_old = dir.path().join("fuigo.tmp-link");
    let leftover_new = dir.path().join("fuigo.123-0.tmp-link");
    std::os::unix::fs::symlink(&target, &leftover_old).unwrap();
    std::os::unix::fs::symlink(&target, &leftover_new).unwrap();

    // max_age = ZERO: every leftover is stale and removed; the active `fuigo` link (no `.tmp-link` suffix) is untouched
    sweep_stale_tmp_links(&link, Duration::ZERO).await;
    assert!(!leftover_old.exists() && !leftover_new.exists());
    assert!(link.is_symlink(), "active link must be preserved");

    // A fresh leftover under a real max_age is preserved; it could be a concurrent updater's swap still in flight
    let fresh = dir.path().join("fuigo.999-9.tmp-link");
    std::os::unix::fs::symlink(&target, &fresh).unwrap();
    sweep_stale_tmp_links(&link, Duration::from_secs(3600)).await;
    assert!(fresh.exists(), "fresh tmp-link must be preserved");
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_multiple_sequential_swaps() {
    // Simulate four sequential swaps, v1 through v4
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("fuigo");

    for i in 1..=4 {
        let target = dir.path().join(format!("binary-v{}", i));
        std::fs::write(&target, format!("content-v{}", i)).unwrap();
        atomic_symlink_swap(&target, &link).await.unwrap();

        assert!(link.is_symlink());
        assert_eq!(
            std::fs::read_to_string(&link).unwrap(),
            format!("content-v{}", i)
        );
    }

    // All old binaries should still be on disk.
    for i in 1..=4 {
        let target = dir.path().join(format!("binary-v{}", i));
        assert!(target.exists(), "binary-v{} should still exist", i);
    }

    let tmp_link = link.with_extension("tmp-link");
    assert!(!tmp_link.exists(), "no temp link should remain");
}
#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_with_relative_target() {
    // When given a relative path, the symlink stores a relative target.
    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("downloads");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    std::fs::write(downloads.join("grok-0.1.203"), "v203").unwrap();

    let rel_target = std::path::Path::new("../downloads/grok-0.1.203");
    let link = bin.join("fuigo");
    atomic_symlink_swap(rel_target, &link).await.unwrap();

    assert!(link.is_symlink());
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.1.203")
    );
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v203");
}

#[cfg(unix)]
#[test]
fn test_relative_symlink_target_sibling_dirs() {
    // bin/fuigo -> ../downloads/grok-0.1.203
    let target = std::path::Path::new("/home/alice/.fuigo/downloads/grok-0.1.203");
    let link = std::path::Path::new("/home/alice/.fuigo/bin/fuigo");
    let result = relative_symlink_target(target, link);
    assert_eq!(
        result,
        std::path::PathBuf::from("../downloads/grok-0.1.203")
    );
}

#[cfg(unix)]
#[test]
fn test_relative_symlink_target_same_dir() {
    // downloads/fuigo-latest -> grok-0.1.203 (same directory)
    let target = std::path::Path::new("/home/alice/.fuigo/downloads/grok-0.1.203");
    let link = std::path::Path::new("/home/alice/.fuigo/downloads/fuigo-latest");
    let result = relative_symlink_target(target, link);
    assert_eq!(result, std::path::PathBuf::from("grok-0.1.203"));
}

#[cfg(unix)]
#[test]
fn test_relative_symlink_target_cross_tree_stays_absolute() {
    // /usr/local/bin/fuigo -> /home/alice/.fuigo/downloads/grok-0.1.203
    // Different grandparents, so the target should stay absolute
    let target = std::path::Path::new("/home/alice/.fuigo/downloads/grok-0.1.203");
    let link = std::path::Path::new("/usr/local/bin/fuigo");
    let result = relative_symlink_target(target, link);
    assert_eq!(
        result,
        std::path::PathBuf::from("/home/alice/.fuigo/downloads/grok-0.1.203")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_relative_symlink_survives_directory_move() {
    // Simulates Docker bind-mount: create ~/.fuigo/ layout at path A,
    // then move it to path B and verify the symlink still resolves.
    let dir = tempfile::tempdir().unwrap();

    // Create alice's layout
    let alice = dir.path().join("alice").join(".fuigo");
    let alice_downloads = alice.join("downloads");
    let alice_bin = alice.join("bin");
    std::fs::create_dir_all(&alice_downloads).unwrap();
    std::fs::create_dir_all(&alice_bin).unwrap();
    std::fs::write(alice_downloads.join("grok-0.1.203"), "binary-content").unwrap();

    // Create a relative symlink (what relative_symlink_target produces)
    let rel_target = std::path::Path::new("../downloads/grok-0.1.203");
    let link = alice_bin.join("fuigo");
    atomic_symlink_swap(rel_target, &link).await.unwrap();

    // Verify it works at the original location
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "binary-content");

    // "Bind-mount" to bob: copy the entire .fuigo tree
    let bob_home = dir.path().join("bob");
    std::fs::create_dir_all(&bob_home).unwrap();
    let bob = bob_home.join(".fuigo");
    let copy_status = std::process::Command::new("cp")
        .args(["-a", alice.to_str().unwrap(), bob.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(copy_status.success());

    // Verify the symlink resolves at bob's path too
    let bob_link = bob.join("bin").join("fuigo");
    assert!(bob_link.is_symlink());
    assert_eq!(
        std::fs::read_link(&bob_link).unwrap(),
        std::path::PathBuf::from("../downloads/grok-0.1.203"),
        "symlink target should be relative"
    );
    assert_eq!(
        std::fs::read_to_string(&bob_link).unwrap(),
        "binary-content",
        "relative symlink should resolve at the new path"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_atomic_symlink_swap_broken_symlink_target() {
    // If the current symlink is broken (target deleted externally), the swap should still succeed
    let dir = tempfile::tempdir().unwrap();

    let link = dir.path().join("fuigo");
    // Create a broken symlink that points to a file that doesn't exist
    std::os::unix::fs::symlink(dir.path().join("deleted-binary"), &link).unwrap();
    assert!(link.is_symlink());
    assert!(!link.exists(), "broken symlink should not 'exist'");

    // New target to swap to.
    let target = dir.path().join("binary-v2");
    std::fs::write(&target, "v2").unwrap();

    atomic_symlink_swap(&target, &link).await.unwrap();

    assert!(link.is_symlink());
    assert!(link.exists(), "symlink should now resolve");
    assert_eq!(std::fs::read_to_string(&link).unwrap(), "v2");
}

#[test]
fn test_needs_update_prerelease_to_stable_forces_install() {
    // An inadmissible current version (a pre-release on the stable channel) forces an install even if the candidate is semver-lower
    assert_eq!(
        needs_update("0.1.149-alpha.1", "0.1.148", "stable", false),
        Some(true)
    );
    assert_eq!(
        needs_update("0.1.148-alpha.3", "0.1.148", "stable", false),
        Some(true)
    );
}

#[test]
fn test_needs_update_stable_to_alpha_no_install_when_candidate_equal() {
    // Server returns max(stable, alpha) for alpha channel
    // When the user's stable version already IS the candidate, no install is needed
    assert_eq!(
        needs_update("0.1.148", "0.1.148", "alpha", false),
        Some(false)
    );
}

#[test]
fn test_needs_update_stable_channel_never_gets_prerelease() {
    assert_eq!(
        needs_update("0.1.139", "0.1.140-alpha.1", "stable", false),
        Some(false)
    );
    assert_eq!(
        needs_update("0.1.0", "0.1.1-beta.1", "stable", false),
        Some(false)
    );
}

#[test]
fn test_needs_update_valid_current_only_upgrades() {
    // An admissible current version on the target channel gets a pure semver comparison (allow_downgrade=false)
    assert_eq!(
        needs_update("0.1.140", "0.1.141", "stable", false),
        Some(true)
    );
    assert_eq!(
        needs_update("0.1.141", "0.1.140", "stable", false),
        Some(false)
    );
    assert_eq!(
        needs_update("0.1.140-alpha.8", "0.1.140", "alpha", false),
        Some(true)
    );
    assert_eq!(
        needs_update("0.1.140", "0.1.139-alpha.5", "alpha", false),
        Some(false)
    );
    // Alpha to newer alpha: upgrade
    assert_eq!(
        needs_update("0.1.148-alpha.1", "0.1.148-alpha.3", "alpha", false),
        Some(true)
    );
    // Alpha to older alpha: no downgrade (allow_downgrade=false)
    assert_eq!(
        needs_update("0.1.148-alpha.3", "0.1.148-alpha.2", "alpha", false),
        Some(false)
    );
}

#[test]
fn test_needs_update_large_version_numbers() {
    // Ensure no overflow on realistic version numbers
    assert_eq!(
        needs_update("0.1.140", "0.1.999", "stable", false),
        Some(true)
    );
    assert_eq!(
        needs_update("0.1.999", "0.2.0", "stable", false),
        Some(true)
    );
    assert_eq!(
        needs_update("99.99.99", "100.0.0", "stable", false),
        Some(true)
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_keeps_current_plus_one() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // Simulate 5 old fuigo binaries in downloads dir.
    for v in ["0.1.140", "0.1.141", "0.1.142", "0.1.143", "0.1.144"] {
        std::fs::write(d.join(format!("fuigo-{}-macos-aarch64", v)), v).unwrap();
    }
    std::fs::write(d.join("fuigo-0.1.145-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.145").await;

    // Current must survive.
    assert!(d.join("fuigo-0.1.145-macos-aarch64").exists(), "current");
    // Newest old version (0.1.144) must survive.
    assert!(d.join("fuigo-0.1.144-macos-aarch64").exists(), "N-1");
    // Everything else should be deleted.
    assert!(
        !d.join("fuigo-0.1.143-macos-aarch64").exists(),
        "0.1.143 should be deleted"
    );
    assert!(
        !d.join("fuigo-0.1.142-macos-aarch64").exists(),
        "0.1.142 should be deleted"
    );
    assert!(
        !d.join("fuigo-0.1.141-macos-aarch64").exists(),
        "0.1.141 should be deleted"
    );
    assert!(
        !d.join("fuigo-0.1.140-macos-aarch64").exists(),
        "0.1.140 should be deleted"
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_does_not_touch_other_binaries() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // fuigo and fuigo-pager should not interfere with each other.
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "old-fuigo").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current-fuigo").unwrap();
    std::fs::write(d.join("fuigo-pager-0.1.140-macos-aarch64"), "old-pager").unwrap();
    std::fs::write(d.join("fuigo-pager-0.1.141-macos-aarch64"), "current-pager").unwrap();
    std::fs::write(d.join("grok-0.1.100-macos-aarch64"), "upstream-owned").unwrap();

    // Cleanup only fuigo; pager files must be untouched
    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
    assert!(d.join("fuigo-0.1.140-macos-aarch64").exists()); // only old, kept as N-1
    assert!(
        d.join("fuigo-pager-0.1.140-macos-aarch64").exists(),
        "pager untouched"
    );
    assert!(
        d.join("fuigo-pager-0.1.141-macos-aarch64").exists(),
        "pager untouched"
    );
    assert!(
        d.join("grok-0.1.100-macos-aarch64").exists(),
        "upstream-owned binary untouched"
    );
}

/// Backdate a file's mtime past [`STALE_TMP_AGE`] so cleanup treats it as an abandoned download / genuinely old binary.
fn make_stale(path: &std::path::Path) {
    let old = std::time::SystemTime::now() - (STALE_TMP_AGE + Duration::from_secs(60));
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_times(std::fs::FileTimes::new().set_modified(old))
        .unwrap();
}

/// Backdate every file in `dir`.
/// Cleanup deliberately never deletes a freshly-written binary or temp file (it may belong to a concurrent in-flight install).
/// Retention-policy tests must therefore age their fixtures to look like real leftovers from previous releases.
fn make_all_stale(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            make_stale(&p);
        }
    }
}

#[tokio::test]
async fn test_cleanup_old_downloads_removes_stale_tmp_keeps_fresh_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // Stale tmp: abandoned by a crashed updater, so it is swept
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp"), "partial").unwrap();
    make_stale(&d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp"));
    // Fresh tmp: a concurrent updater's in-flight download is kept, or its atomic rename would fail with ENOENT
    std::fs::write(d.join("fuigo-0.1.142-macos-aarch64.77-0.tmp"), "inflight").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(
        !d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp").exists(),
        "stale tmp cleaned up"
    );
    assert!(
        d.join("fuigo-0.1.142-macos-aarch64.77-0.tmp").exists(),
        "fresh in-flight tmp must NOT be swept"
    );
    assert!(
        d.join("fuigo-0.1.141-macos-aarch64").exists(),
        "current kept"
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_keeps_fresh_versioned_binary() {
    // A versioned binary written moments ago may be a concurrent installer's just-renamed download whose symlink swap hasn't happened yet
    // Even when the retention policy would otherwise delete it, it must survive until it ages
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // Three old versions and the current: policy would delete .138 and .139
    for v in ["0.1.138", "0.1.139", "0.1.140"] {
        std::fs::write(d.join(format!("fuigo-{v}-macos-aarch64")), v).unwrap();
    }
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();
    make_all_stale(d);
    // .138 is re-written NOW, simulating a racer that just renamed its download into place (e.g. a rollback install racing an upgrade).
    std::fs::write(d.join("fuigo-0.1.138-macos-aarch64"), "in-flight").unwrap();

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists(), "current");
    assert!(d.join("fuigo-0.1.140-macos-aarch64").exists(), "N-1 kept");
    assert!(
        d.join("fuigo-0.1.138-macos-aarch64").exists(),
        "fresh just-renamed binary must NOT be deleted"
    );
    assert!(
        !d.join("fuigo-0.1.139-macos-aarch64").exists(),
        "genuinely old binary still swept"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_cleanup_old_downloads_skips_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    // fuigo-latest is a symlink, so it must be skipped
    let target = d.join("fuigo-0.1.141-macos-aarch64");
    std::fs::write(&target, "current").unwrap();
    std::os::unix::fs::symlink(&target, d.join("fuigo-latest")).unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(
        d.join("fuigo-latest").exists(),
        "symlink must not be deleted"
    );
    assert!(target.exists(), "current must not be deleted");
}
#[tokio::test]
async fn test_cleanup_old_downloads_version_prefix_collision() {
    // Regression test: version "0.1.14" must not protect "0.1.140", "0.1.141", etc.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    std::fs::write(d.join("fuigo-0.1.14-macos-aarch64"), "current").unwrap();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "old-140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "old-141").unwrap();
    std::fs::write(d.join("fuigo-0.1.13-macos-aarch64"), "old-13").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.14").await;

    // Current must survive.
    assert!(
        d.join("fuigo-0.1.14-macos-aarch64").exists(),
        "current 0.1.14"
    );
    assert!(
        d.join("fuigo-0.1.141-macos-aarch64").exists(),
        "N-1 is 0.1.141"
    );
    assert!(
        !d.join("fuigo-0.1.140-macos-aarch64").exists(),
        "0.1.140 should be deleted"
    );
    assert!(
        !d.join("fuigo-0.1.13-macos-aarch64").exists(),
        "0.1.13 should be deleted"
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_pager_multi_version() {
    // Verify cleanup works for fuigo-pager with multiple old versions.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    for v in ["0.1.148", "0.1.149", "0.1.150"] {
        std::fs::write(d.join(format!("fuigo-pager-{}-linux-x64", v)), v).unwrap();
    }
    std::fs::write(d.join("fuigo-pager-0.1.151-linux-x64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo-pager", "0.1.151").await;

    assert!(d.join("fuigo-pager-0.1.151-linux-x64").exists(), "current");
    assert!(d.join("fuigo-pager-0.1.150-linux-x64").exists(), "N-1 kept");
    assert!(
        !d.join("fuigo-pager-0.1.149-linux-x64").exists(),
        "0.1.149 deleted"
    );
    assert!(
        !d.join("fuigo-pager-0.1.148-linux-x64").exists(),
        "0.1.148 deleted"
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_npm_layout() {
    // npm layout: files are just `fuigo-{version}` (no platform suffix).
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    for v in ["0.1.138", "0.1.139", "0.1.140"] {
        std::fs::write(d.join(format!("fuigo-{}", v)), v).unwrap();
    }
    std::fs::write(d.join("fuigo-0.1.141"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("fuigo-0.1.141").exists(), "current");
    assert!(d.join("fuigo-0.1.140").exists(), "N-1 kept");
    assert!(!d.join("fuigo-0.1.139").exists(), "0.1.139 deleted");
    assert!(!d.join("fuigo-0.1.138").exists(), "0.1.138 deleted");
}

#[tokio::test]
async fn test_cleanup_old_downloads_alpha_versions() {
    // Alpha version filenames include pre-release tags:
    //   fuigo-0.1.150-alpha.1-macos-aarch64
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    std::fs::write(d.join("fuigo-0.1.148-alpha.1-macos-aarch64"), "alpha-148-1").unwrap();
    std::fs::write(d.join("fuigo-0.1.148-alpha.2-macos-aarch64"), "alpha-148-2").unwrap();
    std::fs::write(d.join("fuigo-0.1.149-alpha.1-macos-aarch64"), "alpha-149-1").unwrap();
    // Current version is the newest alpha.
    std::fs::write(d.join("fuigo-0.1.150-alpha.1-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.150-alpha.1").await;

    // Current must survive.
    assert!(
        d.join("fuigo-0.1.150-alpha.1-macos-aarch64").exists(),
        "current alpha"
    );
    // Newest old (0.1.149-alpha.1) kept as N-1.
    assert!(
        d.join("fuigo-0.1.149-alpha.1-macos-aarch64").exists(),
        "N-1 alpha"
    );
    // Older alphas deleted.
    assert!(
        !d.join("fuigo-0.1.148-alpha.2-macos-aarch64").exists(),
        "0.1.148-alpha.2 deleted"
    );
    assert!(
        !d.join("fuigo-0.1.148-alpha.1-macos-aarch64").exists(),
        "0.1.148-alpha.1 deleted"
    );
}

#[tokio::test]
async fn test_cleanup_old_downloads_mixed_stable_and_alpha() {
    // Mix of stable and alpha binaries in the same directory.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();

    std::fs::write(d.join("fuigo-0.1.148-macos-aarch64"), "stable-148").unwrap();
    std::fs::write(d.join("fuigo-0.1.149-alpha.1-macos-aarch64"), "alpha-149").unwrap();
    std::fs::write(d.join("fuigo-0.1.149-macos-aarch64"), "stable-149").unwrap();
    // Current is a stable release.
    std::fs::write(d.join("fuigo-0.1.150-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.150").await;

    // Current must survive.
    assert!(d.join("fuigo-0.1.150-macos-aarch64").exists(), "current");
    // Newest old is 0.1.149 stable (semver: 0.1.149 > 0.1.149-alpha.1).
    assert!(
        d.join("fuigo-0.1.149-macos-aarch64").exists(),
        "N-1 is stable 0.1.149"
    );
    // The rest should be deleted.
    assert!(
        !d.join("fuigo-0.1.149-alpha.1-macos-aarch64").exists(),
        "alpha 0.1.149-alpha.1 deleted"
    );
    assert!(
        !d.join("fuigo-0.1.148-macos-aarch64").exists(),
        "stable 0.1.148 deleted"
    );
}

// ──────────────────────────────────────────────────────────────────────
// reinstall_hint
// ──────────────────────────────────────────────────────────────────────

#[test]
fn test_reinstall_hint_npm_mentions_npm_command() {
    let hint = reinstall_hint("npm", "stable");
    assert!(hint.contains("npm i -g"), "should suggest npm i -g: {hint}");
    assert!(hint.contains("fuigo"), "should name the package: {hint}");
}

#[test]
fn test_reinstall_hint_gh_release_mentions_gh_command() {
    let hint = reinstall_hint("gh-release", "stable");
    assert!(
        hint.contains("gh release download"),
        "should suggest gh release download: {hint}"
    );
    assert!(
        hint.contains("FerroxLabs/fuigo"),
        "should name the repo: {hint}"
    );
}

#[test]
fn test_reinstall_hint_internal_mentions_platform_installer() {
    // These three tests used to pin the shape of a shell one-liner:
    // `curl -fsSL https://x.ai/cli/install.sh | bash` / `irm … | iex`, that
    // FUIGO_CHANNEL had to prefix `bash` and not `curl`, and that the enterprise
    // channel used its own bootstrap script. All of that subtlety existed only
    // because shell one-liners are fiddly -- and all of it pointed at xAI's
    // installer, which installs grok-build, not Fuigo. Following that hint would
    // have replaced the user's Fuigo with a different product.
    //
    // Fuigo ships as the npm package `fuigo` plus six `@fuigo/<platform>`
    // binaries and nothing else, so npm is the only install path that yields
    // Fuigo. A channel is an npm dist-tag; stable is `@latest`.
    let hint = reinstall_hint("internal", "stable");
    assert!(hint.contains("npm i -g fuigo@latest"), "{hint}");
    assert!(
        !hint.contains("x.ai") && !hint.contains("install.sh") && !hint.contains("install.ps1"),
        "must not send a Fuigo user to xAI's installer: {hint}"
    );
    assert!(
        !hint.contains("FUIGO_CHANNEL"),
        "npm carries the channel in the tag, not an env var: {hint}"
    );
}

#[test]
fn test_reinstall_hint_internal_alpha_sets_channel() {
    let hint = reinstall_hint("internal", "alpha");
    assert!(hint.contains("npm i -g fuigo@alpha"), "{hint}");
    assert!(!hint.contains("FUIGO_CHANNEL"), "{hint}");
}

#[test]
fn test_reinstall_hint_enterprise_uses_npm_like_every_other_channel() {
    // Enterprise previously had its own bootstrap script. Fuigo publishes no
    // enterprise artifact -- there is no Fuigo enterprise CDN, only npm -- so
    // enterprise resolves to the `@enterprise` dist-tag like any other channel.
    // NOTE FOR REVIEW: this presumes that dist-tag is actually published. If it
    // is not, enterprise users get a 404 from npm instead of a wrong product;
    // decide whether to publish the tag or fold enterprise into @latest.
    let hint = reinstall_hint("internal", "enterprise");
    assert!(hint.contains("npm i -g fuigo@enterprise"), "{hint}");
    assert!(
        !hint.contains("enterprise-install."),
        "must not point at xAI's enterprise bootstrap: {hint}"
    );
}

#[test]
fn test_reinstall_hint_malformed_channel_falls_back_to_stable() {
    // Free-text config channels never reach the shell one-liner unless they are plain [A-Za-z0-9._-] tokens
    for bad in ["al pha", "x'; rm -rf ~;'", "a\"b", ""] {
        let hint = reinstall_hint("internal", bad);
        assert!(
            !hint.contains("FUIGO_CHANNEL"),
            "malformed channel {bad:?} must fall back to stable: {hint}"
        );
    }
}

#[test]
fn test_reinstall_hint_unknown_falls_back_to_internal() {
    // Unknown installer falls back to the same hint as "internal".
    let unknown = reinstall_hint("homebrew", "stable");
    let internal = reinstall_hint("internal", "stable");
    assert_eq!(unknown, internal);
}

#[test]
fn test_reinstall_hint_empty_falls_back_to_internal() {
    let hint = reinstall_hint("", "stable");
    assert_eq!(hint, reinstall_hint("internal", "stable"));
}

#[test]
fn test_smoke_test_failure_messages_distinguish_causes() {
    let timeout = SmokeTestFailure::Timeout.to_string();
    assert!(
        timeout.contains(&format!(
            "timed out after {}s",
            SMOKE_TEST_TIMEOUT.as_secs()
        )),
        "{timeout}"
    );
    let spawn = SmokeTestFailure::Spawn("os error 2".into()).to_string();
    assert!(spawn.contains("could not start: os error 2"), "{spawn}");
    let nz = SmokeTestFailure::NonZero {
        status: "137".into(),
        stderr: "killed".into(),
    }
    .to_string();
    assert!(nz.contains("exited 137"), "{nz}");
    assert!(nz.contains("stderr: killed"), "{nz}");
}

#[test]
fn test_truncate_err() {
    assert_eq!(truncate_err("  short  ", 10), "short");
    assert_eq!(truncate_err("abcdefghij", 8), "abcde...");
}

/// Every failure kind classifies from its typed source; unmarked errors (npm / gh-release) fall through to `Other`.
#[test]
fn test_classify_install_error() {
    let download: anyhow::Error = InstallPhaseError::Download(anyhow::anyhow!("HTTP 404")).into();
    assert_eq!(
        classify_install_error(&download),
        CliUpdateErrorKind::Download
    );
    let activate: anyhow::Error =
        InstallPhaseError::Activate(anyhow::anyhow!("rename failed")).into();
    assert_eq!(
        classify_install_error(&activate),
        CliUpdateErrorKind::Activate
    );
    assert_eq!(
        classify_install_error(&anyhow::anyhow!("npm install failed")),
        CliUpdateErrorKind::Other
    );
    for (smoke, expected) in [
        (SmokeTestFailure::Timeout, CliUpdateErrorKind::SmokeTimeout),
        (
            SmokeTestFailure::Spawn("os error 2".into()),
            CliUpdateErrorKind::SmokeSpawn,
        ),
        (
            SmokeTestFailure::NonZero {
                status: "137".into(),
                stderr: String::new(),
            },
            CliUpdateErrorKind::SmokeNonzero,
        ),
    ] {
        assert_eq!(classify_install_error(&smoke.into()), expected);
    }
}

// ──────────────────────────────────────────────────────────────────────
// UpdateStatus serialization (camelCase contract for --json clients)
// ──────────────────────────────────────────────────────────────────────

fn make_status() -> UpdateStatus {
    UpdateStatus {
        current_version: "0.1.150".to_string(),
        latest_version: Some("0.1.151".to_string()),
        update_available: true,
        installer: Some("npm".to_string()),
        channel: "stable".to_string(),
        auto_update: Some(true),
        error: None,
    }
}

#[test]
fn test_update_status_serializes_camel_case_keys() {
    let s = make_status();
    let v = serde_json::to_value(&s).unwrap();
    let obj = v.as_object().unwrap();
    assert!(obj.contains_key("currentVersion"));
    assert!(obj.contains_key("latestVersion"));
    assert!(obj.contains_key("updateAvailable"));
    assert!(obj.contains_key("installer"));
    assert!(obj.contains_key("channel"));
    assert!(obj.contains_key("autoUpdate"));
    assert!(obj.contains_key("error"));
    // Snake-case names must NOT leak.
    assert!(!obj.contains_key("current_version"));
    assert!(!obj.contains_key("latest_version"));
    assert!(!obj.contains_key("update_available"));
    assert!(!obj.contains_key("auto_update"));
}

#[test]
fn test_update_status_field_values_round_trip_through_json() {
    let s = make_status();
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["currentVersion"], "0.1.150");
    assert_eq!(v["latestVersion"], "0.1.151");
    assert_eq!(v["updateAvailable"], true);
    assert_eq!(v["installer"], "npm");
    assert_eq!(v["channel"], "stable");
    assert_eq!(v["autoUpdate"], true);
    assert!(v["error"].is_null());
}

#[test]
fn test_update_status_optional_none_serializes_to_null() {
    let s = UpdateStatus {
        current_version: "0.1.150".to_string(),
        latest_version: None,
        update_available: false,
        installer: None,
        channel: "stable".to_string(),
        auto_update: None,
        error: None,
    };
    let v = serde_json::to_value(&s).unwrap();
    assert!(v["latestVersion"].is_null());
    assert!(v["installer"].is_null());
    assert!(v["autoUpdate"].is_null());
    assert!(v["error"].is_null());
    assert_eq!(v["updateAvailable"], false);
}
// ──────────────────────────────────────────────────────────────────────
// needs_update — additional edge cases
// ──────────────────────────────────────────────────────────────────────

#[test]
fn test_needs_update_empty_current_returns_none() {
    assert_eq!(needs_update("", "0.1.141", "stable", false), None);
}

#[test]
fn test_needs_update_empty_latest_returns_none() {
    assert_eq!(needs_update("0.1.141", "", "stable", false), None);
}

#[test]
fn test_needs_update_whitespace_returns_none() {
    // Leading/trailing whitespace is not stripped; semver::parse rejects it
    assert_eq!(needs_update("  0.1.141", "0.1.142", "stable", false), None);
    assert_eq!(needs_update("0.1.141", "0.1.142  ", "stable", false), None);
}

#[test]
fn test_needs_update_channel_is_case_sensitive() {
    // "STABLE", "Stable", "ENTERPRISE" etc. are not recognized; the channel must be exact lowercase.
    assert_eq!(needs_update("0.1.140", "0.1.141", "STABLE", false), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "Stable", false), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "ALPHA", false), None);
    assert_eq!(
        needs_update("0.1.140", "0.1.141", "ENTERPRISE", false),
        None
    );
}

#[test]
fn test_needs_update_unknown_channels_return_none() {
    // Unknown channels (not stable/alpha/enterprise) return None.
    assert_eq!(needs_update("0.1.140", "0.1.141", "beta", false), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "nightly", false), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "", false), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "rc", false), None);
    // Enterprise is explicitly supported (behaves like stable).
    assert_eq!(
        needs_update("0.1.140", "0.1.141", "enterprise", false),
        Some(true)
    );
    // Unknown channels return None regardless of allow_downgrade.
    assert_eq!(needs_update("0.1.140", "0.1.141", "beta", true), None);
    assert_eq!(needs_update("0.1.140", "0.1.141", "", true), None);
}

#[test]
fn test_needs_update_zero_versions() {
    assert_eq!(needs_update("0.0.0", "0.0.1", "stable", false), Some(true));
    assert_eq!(needs_update("0.0.0", "0.0.0", "stable", false), Some(false));
}

#[test]
fn test_needs_update_major_version_jump() {
    assert_eq!(needs_update("0.9.99", "1.0.0", "stable", false), Some(true));
    assert_eq!(
        needs_update("1.99.99", "2.0.0", "stable", false),
        Some(true)
    );
    // Major downgrade: not an upgrade (allow_downgrade=false).
    assert_eq!(
        needs_update("2.0.0", "1.99.99", "stable", false),
        Some(false)
    );
}

#[test]
fn test_needs_update_alpha_to_alpha_same_version_not_upgrade() {
    assert_eq!(
        needs_update("0.1.150-alpha.5", "0.1.150-alpha.5", "alpha", false),
        Some(false)
    );
}

#[test]
fn test_needs_update_alpha_to_beta_same_base_is_upgrade_per_semver() {
    // semver: alpha.5 < beta.1 (lexicographic on identifiers per spec)
    assert_eq!(
        needs_update("0.1.150-alpha.5", "0.1.150-beta.1", "alpha", false),
        Some(true)
    );
}

#[test]
fn test_needs_update_with_build_metadata_uses_semver_crate_ordering() {
    // SUBTLE: per the semver SPEC, build metadata (after `+`) MUST be ignored when determining version precedence
    // However the `semver` crate's `PartialOrd` impl compares build metadata lexicographically for differing values
    // So `0.1.141+xyz > 0.1.141+abc` returns true here even though spec-wise they are equal
    //
    // This means CI publishers MUST NOT publish multiple builds of the same version differing only in build metadata
    // Auto-update would bounce users between them
    // Today our pipeline doesn't, so this is latent; the test locks in the surprising behavior so it can't change silently
    assert_eq!(
        needs_update("0.1.141+abc", "0.1.141+xyz", "stable", false),
        Some(true),
        "semver crate orders by build metadata lexicographically (contra spec)"
    );
    // No build metadata vs with build metadata: the semver crate treats a version with build metadata as greater than the same version without it
    assert_eq!(
        needs_update("0.1.141", "0.1.141+abc", "stable", false),
        Some(true)
    );
}

#[test]
fn test_needs_update_partial_versions_rejected() {
    assert_eq!(needs_update("0.1", "0.1.141", "stable", false), None);
    assert_eq!(needs_update("0", "0.1.141", "stable", false), None);
    assert_eq!(needs_update("0.1.141", "1", "stable", false), None);
}

#[test]
fn test_needs_update_alpha_channel_with_invalid_versions_returns_none() {
    // Same parse-failure behavior on alpha as stable.
    assert_eq!(needs_update("garbage", "0.1.141", "alpha", false), None);
    assert_eq!(needs_update("0.1.141", "garbage", "alpha", false), None);
}

#[test]
fn test_needs_update_alpha_channel_treats_release_as_higher_than_prerelease() {
    // On alpha channel, a release version is semver-higher than its matching pre-release: 0.1.150 > 0.1.150-alpha.99
    assert_eq!(
        needs_update("0.1.150-alpha.99", "0.1.150", "alpha", false),
        Some(true)
    );
}

#[test]
fn test_needs_update_stable_does_not_install_when_pre_and_pre() {
    // current is pre-release, latest is also pre-release on stable channel: latest is rejected as pre-release, so no install
    assert_eq!(
        needs_update("0.1.150-alpha.1", "0.1.151-alpha.1", "stable", false),
        Some(false)
    );
}

// ──────────────────────────────────────────────────────────────────────
// needs_update — allow_downgrade=true (rollback support)
// ──────────────────────────────────────────────────────────────────────

#[test]
fn test_needs_update_downgrade_stable_when_allowed() {
    // Rollback scenario: stable pointer moved from 0.2.7 to 0.2.5
    // GCS/internal installer: allow_downgrade=true triggers the update
    assert_eq!(needs_update("0.2.7", "0.2.5", "stable", true), Some(true));
}

#[test]
fn test_needs_update_downgrade_stable_blocked_when_disallowed() {
    // Same rollback scenario but npm installer: allow_downgrade=false blocks the update
    assert_eq!(needs_update("0.2.7", "0.2.5", "stable", false), Some(false));
}

#[test]
fn test_needs_update_downgrade_alpha_when_allowed() {
    // Alpha rollback: pointer moved backward.
    assert_eq!(needs_update("0.2.7", "0.2.5", "alpha", true), Some(true));
    // Alpha pre-release downgrade.
    assert_eq!(
        needs_update("0.1.148-alpha.3", "0.1.148-alpha.2", "alpha", true),
        Some(true)
    );
}

#[test]
fn test_needs_update_downgrade_enterprise_when_allowed() {
    assert_eq!(
        needs_update("0.1.207", "0.1.206", "enterprise", true),
        Some(true)
    );
}

#[test]
fn test_needs_update_same_version_unaffected_by_allow_downgrade() {
    // Same version means no update regardless of allow_downgrade setting
    assert_eq!(needs_update("0.2.5", "0.2.5", "stable", true), Some(false));
    assert_eq!(needs_update("0.2.5", "0.2.5", "stable", false), Some(false));
    assert_eq!(needs_update("0.2.5", "0.2.5", "alpha", true), Some(false));
}

#[test]
fn test_needs_update_upgrade_unaffected_by_allow_downgrade() {
    // Upgrade works regardless of allow_downgrade setting.
    assert_eq!(needs_update("0.2.5", "0.2.7", "stable", true), Some(true));
    assert_eq!(needs_update("0.2.5", "0.2.7", "stable", false), Some(true));
    assert_eq!(needs_update("0.2.5", "0.2.7", "alpha", true), Some(true));
    assert_eq!(needs_update("0.2.5", "0.2.7", "alpha", false), Some(true));
}

#[test]
fn test_needs_update_downgrade_major_version_when_allowed() {
    // Major version downgrade (e.g. a v2 to v1 rollback).
    assert_eq!(needs_update("2.0.0", "1.99.99", "stable", true), Some(true));
}

#[test]
fn test_needs_update_downgrade_prerelease_still_rejected_on_stable() {
    // Even with allow_downgrade=true, pre-release targets are rejected on stable/enterprise channels (safety net)
    assert_eq!(
        needs_update("0.2.7", "0.2.5-alpha.1", "stable", true),
        Some(false)
    );
    assert_eq!(
        needs_update("0.2.7", "0.2.5-alpha.1", "enterprise", true),
        Some(false)
    );
}

#[test]
fn test_needs_update_prerelease_current_forces_install_regardless_of_allow_downgrade() {
    // A pre-release current on the stable channel forces an install, independent of allow_downgrade
    assert_eq!(
        needs_update("0.1.149-alpha.1", "0.1.148", "stable", true),
        Some(true)
    );
    assert_eq!(
        needs_update("0.1.149-alpha.1", "0.1.148", "stable", false),
        Some(true)
    );
}

// ──────────────────────────────────────────────────────────────────────
// installer_allows_downgrade
// ──────────────────────────────────────────────────────────────────────

#[test]
fn test_installer_allows_downgrade_internal() {
    assert!(installer_allows_downgrade("internal"));
}

/// R110 (U2): gh-release has no authoritative pointer ("latest" comes from the release list), so an automatic
/// update never goes down; only an explicit `--force` (or `--version`) may.
#[test]
fn test_installer_allows_downgrade_gh_release_only_when_forced() {
    assert!(!installer_allows_downgrade("gh-release"));
    assert!(installer_allows_forced_downgrade("gh-release"));
    assert!(installer_allows_forced_downgrade("internal"));
    assert!(!installer_allows_forced_downgrade("npm"));
    assert!(!installer_allows_forced_downgrade("unknown"));
}

/// R110 (U1): the `SHA256SUMS` entry is matched on the exact asset name, in text or binary mode.
#[test]
fn gh_sums_entry_matches_the_exact_asset_name() {
    let sums = "AAAA  fuigo-1.0.21-linux-x86_64.tar.gz\nbbbb  fuigo-1.0.21-linux-x86_64\ncccc *fuigo-1.0.21-macos-aarch64\n";
    assert_eq!(
        gh_sums_entry(sums, "fuigo-1.0.21-linux-x86_64").as_deref(),
        Some("bbbb")
    );
    assert_eq!(
        gh_sums_entry(sums, "fuigo-1.0.21-macos-aarch64").as_deref(),
        Some("cccc")
    );
    assert_eq!(
        gh_sums_entry(sums, "fuigo-1.0.21-linux-x86_64.tar.gz").as_deref(),
        Some("aaaa")
    );
    assert_eq!(gh_sums_entry(sums, "fuigo-1.0.21-linux"), None);
}

#[test]
fn test_installer_allows_downgrade_npm_blocked() {
    // npm registries can return stale/misconfigured versions, so no downgrade is allowed
    assert!(!installer_allows_downgrade("npm"));
}

#[test]
fn test_installer_allows_downgrade_unknown_blocked() {
    assert!(!installer_allows_downgrade("unknown"));
    assert!(!installer_allows_downgrade(""));
    assert!(!installer_allows_downgrade("homebrew"));
}

// ──────────────────────────────────────────────────────────────────────
// detect_platform
// ──────────────────────────────────────────────────────────────────────
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn test_detect_platform_matches_compile_time_cfg() {
    let (os, arch) = detect_platform().unwrap();
    if cfg!(target_os = "macos") {
        assert_eq!(os, "macos");
    }
    if cfg!(target_os = "linux") {
        assert_eq!(os, "linux");
    }
    if cfg!(target_os = "windows") {
        assert_eq!(os, "windows");
    }
    if cfg!(target_arch = "x86_64") {
        // The one intentional divergence from compile-time cfg: an x86_64 test binary running under Rosetta selects aarch64
        if os == "macos" && running_under_rosetta_on_apple_silicon() {
            assert_eq!(arch, "aarch64");
        } else {
            assert_eq!(arch, "x86_64");
        }
    }
    if cfg!(target_arch = "aarch64") {
        assert_eq!(arch, "aarch64");
    }
}

/// Rosetta correction applies exactly to macos/x86_64 on Apple Silicon; every other (os, arch, host) combination keeps the compile-time arch.
#[test]
fn test_corrected_arch() {
    assert_eq!(corrected_arch("macos", "x86_64", true), "aarch64");
    assert_eq!(corrected_arch("macos", "x86_64", false), "x86_64");
    assert_eq!(corrected_arch("macos", "aarch64", true), "aarch64");
    assert_eq!(corrected_arch("linux", "x86_64", true), "x86_64");
    assert_eq!(corrected_arch("windows", "x86_64", true), "x86_64");
}

// ──────────────────────────────────────────────────────────────────────
// cleanup_old_downloads — additional edge cases
// ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_cleanup_old_downloads_invalid_current_version_is_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "v140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "v141").unwrap();

    // An invalid version string makes cleanup early-return without deleting
    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "not-a-version").await;
    assert!(d.join("fuigo-0.1.140-macos-aarch64").exists());
    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
}
#[tokio::test]
async fn test_cleanup_old_downloads_files_with_non_digit_suffix_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Files matching prefix but with a non-digit-leading suffix must be ignored (e.g. fuigo-latest, fuigo-pager-* when prefix is fuigo).
    std::fs::write(d.join("fuigo-latest"), "alias").unwrap();
    std::fs::write(d.join("fuigo-pager-0.1.141-macos-aarch64"), "pager").unwrap();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "v140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    // fuigo-latest and fuigo-pager-* must be untouched.
    assert!(d.join("fuigo-latest").exists());
    assert!(d.join("fuigo-pager-0.1.141-macos-aarch64").exists());
}

#[tokio::test]
async fn test_cleanup_old_downloads_unparseable_version_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Files with the prefix and a leading digit but unparseable as semver are ignored (not deleted, not counted)
    std::fs::write(d.join("fuigo-9garbage-macos-aarch64"), "junk").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(
        d.join("fuigo-9garbage-macos-aarch64").exists(),
        "unparseable file must be ignored, not deleted"
    );
    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
}

#[tokio::test]
async fn test_cleanup_old_downloads_only_current_present_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
}

#[tokio::test]
async fn test_cleanup_old_downloads_only_one_old_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "v140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    // Only one old version, so it is kept as N-1
    assert!(d.join("fuigo-0.1.140-macos-aarch64").exists(), "N-1 kept");
    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists(), "current");
}

#[tokio::test]
async fn test_cleanup_old_downloads_unrelated_files_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Files that don't start with the prefix must never be touched.
    std::fs::write(d.join("README.md"), "readme").unwrap();
    std::fs::write(d.join("config.toml"), "config").unwrap();
    std::fs::write(d.join("other-tool-0.1.0"), "other").unwrap();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "v140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("README.md").exists());
    assert!(d.join("config.toml").exists());
    assert!(d.join("other-tool-0.1.0").exists());
}

#[tokio::test]
async fn test_cleanup_old_downloads_multiplatform_in_same_dir() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Same version, multiple platforms (uncommon, but possible).
    // Both should be considered "current" via the version equality check.
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "mac").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-linux-x86_64"), "linux").unwrap();
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64"), "old-mac").unwrap();
    std::fs::write(d.join("fuigo-0.1.139-macos-aarch64"), "older-mac").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    // Both platform variants of current must survive.
    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
    assert!(d.join("fuigo-0.1.141-linux-x86_64").exists());
    // N-1 (0.1.140) kept, older deleted.
    assert!(d.join("fuigo-0.1.140-macos-aarch64").exists());
    assert!(!d.join("fuigo-0.1.139-macos-aarch64").exists());
}

#[tokio::test]
async fn test_cleanup_old_downloads_tmp_files_deleted_even_when_unparseable() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // Stale tmp files are deleted regardless of version-parseability.
    std::fs::write(d.join("fuigo-junk.4242-1.tmp"), "partial").unwrap();
    make_stale(&d.join("fuigo-junk.4242-1.tmp"));
    std::fs::write(d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp"), "partial2").unwrap();
    make_stale(&d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp"));
    std::fs::write(d.join("fuigo-0.1.141-macos-aarch64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(
        !d.join("fuigo-junk.4242-1.tmp").exists(),
        "junk tmp deleted"
    );
    assert!(
        !d.join("fuigo-0.1.140-macos-aarch64.4242-0.tmp").exists(),
        "versioned tmp deleted"
    );
    assert!(d.join("fuigo-0.1.141-macos-aarch64").exists());
}
#[tokio::test]
async fn test_cleanup_old_downloads_darwin_platform_recognized() {
    // The `darwin` alias for macOS is in PLATFORM_OS; versions on fuigo-X.Y.Z-darwin-* layouts must split correctly
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::write(d.join("fuigo-0.1.140-darwin-arm64"), "v140").unwrap();
    std::fs::write(d.join("fuigo-0.1.141-darwin-arm64"), "current").unwrap();

    make_all_stale(d);

    cleanup_old_downloads(d, "fuigo", "0.1.141").await;

    assert!(d.join("fuigo-0.1.141-darwin-arm64").exists(), "current");
    assert!(d.join("fuigo-0.1.140-darwin-arm64").exists(), "N-1");
}

// ──────────────────────────────────────────────────────────────────────
// Constants — lock them in so silent renames are caught.
// ──────────────────────────────────────────────────────────────────────

#[test]
fn test_user_facing_constants_are_stable() {
    assert_eq!(PROMPT_UPDATE_NOW, "Update now? [Y/n/d]");
    assert_eq!(
        MSG_AUTO_UPDATE_BACKGROUND,
        "Auto-update running in background."
    );
    assert_eq!(
        MSG_RUN_UPDATE_MANUAL,
        "Run `fuigo update` to get the latest version."
    );
}

// ──────────────────────────────────────────────────────────────────────
// env_installer — env-var based, must run serially.
//
// Resolution order (matches function body):
//   1. FUIGO_INSTALLER (npm | internal | gh-release | gh)
//   2. FUIGO_MANAGED_BY_NPM       → npm
//   3. FUIGO_MANAGED_BY_INTERNAL  → internal
//   4. npm_config_user_agent      → npm
//   5. None
// ──────────────────────────────────────────────────────────────────────

/// Snapshot every installer-related env var so the test can clear them at start and restore them at end.
/// Without the guard, a parent shell that sets e.g. `npm_config_user_agent` (as `npm run` always does) makes every "no env vars" test misbehave.
struct InstallerEnvGuard {
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl InstallerEnvGuard {
    fn isolate() -> Self {
        const VARS: &[&str] = &[
            "FUIGO_INSTALLER",
            "FUIGO_MANAGED_BY_NPM",
            "FUIGO_NPM_LOCAL",
            "FUIGO_MANAGED_BY_INTERNAL",
            "npm_config_user_agent",
            "NPM_TOKEN",
            "NPM_CONFIG_USERCONFIG",
            "npm_config_userconfig",
            "FUIGO_GLOBAL_MANAGER",
        ];
        let prev: Vec<_> = VARS.iter().map(|k| (*k, std::env::var_os(k))).collect();
        unsafe {
            for k in VARS {
                std::env::remove_var(k);
            }
            // No user npm config unless a test names one: the host's ~/.npmrc must not leak into assertions.
            std::env::set_var("NPM_CONFIG_USERCONFIG", "/nonexistent/fuigo-test/.npmrc");
        }
        Self { prev }
    }
}

impl Drop for InstallerEnvGuard {
    fn drop(&mut self) {
        unsafe {
            for (k, v) in &self.prev {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn test_env_installer_no_vars_returns_none() {
    let _g = InstallerEnvGuard::isolate();
    assert_eq!(env_installer(), None);
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_npm() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "npm") };
    assert_eq!(env_installer(), Some("npm"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_internal() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "internal") };
    assert_eq!(env_installer(), Some("internal"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_gh_release() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "gh-release") };
    assert_eq!(env_installer(), Some("gh-release"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_gh_alias() {
    // `gh` is shorthand for `gh-release`.
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "gh") };
    assert_eq!(env_installer(), Some("gh-release"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_uppercase_normalized() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "NPM") };
    assert_eq!(env_installer(), Some("npm"));

    unsafe { std::env::set_var("FUIGO_INSTALLER", "Gh-Release") };
    assert_eq!(env_installer(), Some("gh-release"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_unknown_value_returns_none() {
    // CRITICAL: when the explicit env var is set to something we don't recognize, we early-return None
    // This means we do NOT fall through to the other env vars or to config
    // So `FUIGO_INSTALLER=brew` disables the env-installer detection entirely
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "brew") };
    // Even if MANAGED_BY_NPM is also set, the explicit var wins (and rejects).
    unsafe { std::env::set_var("FUIGO_MANAGED_BY_NPM", "1") };
    assert_eq!(
        env_installer(),
        None,
        "explicit FUIGO_INSTALLER=brew must early-return None, not fall through"
    );
}

#[test]
#[serial_test::serial]
fn test_env_installer_explicit_empty_returns_none() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_INSTALLER", "") };
    assert_eq!(env_installer(), None);
}

#[test]
#[serial_test::serial]
fn test_env_installer_managed_by_npm() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_MANAGED_BY_NPM", "1") };
    assert_eq!(env_installer(), Some("npm"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_managed_by_npm_any_value() {
    // The check is `is_some`, so any value (including empty) wins
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_MANAGED_BY_NPM", "") };
    assert_eq!(env_installer(), Some("npm"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_managed_by_internal() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_MANAGED_BY_INTERNAL", "1") };
    assert_eq!(env_installer(), Some("internal"));
}

#[test]
#[serial_test::serial]
fn test_env_installer_npm_config_user_agent_implies_npm() {
    // npm sets npm_config_user_agent in the env of any process it spawns.
    // The trampoline relies on this fallback when MANAGED_BY_NPM was lost.
    let _g = InstallerEnvGuard::isolate();
    unsafe {
        std::env::set_var(
            "npm_config_user_agent",
            "npm/10.2.0 node/v20.11.0 darwin arm64 workspaces/false",
        )
    };
    assert_eq!(env_installer(), Some("npm"));
}
#[test]
#[serial_test::serial]
fn test_env_installer_explicit_internal_wins_over_npm_managed() {
    // FUIGO_INSTALLER=internal must override an inherited MANAGED_BY_NPM.
    let _g = InstallerEnvGuard::isolate();
    unsafe {
        std::env::set_var("FUIGO_INSTALLER", "internal");
        std::env::set_var("FUIGO_MANAGED_BY_NPM", "1");
    }
    assert_eq!(env_installer(), Some("internal"));
}

/// P30: a project-local or npx copy (`FUIGO_NPM_LOCAL=1`) has no installer, even when an inherited
/// `FUIGO_MANAGED_BY_NPM` or an npm user agent says otherwise, so no automatic path runs `npm i -g` for it.
#[tokio::test]
#[serial_test::serial]
async fn p30_local_npm_copy_has_no_installer() {
    let _g = InstallerEnvGuard::isolate();
    unsafe {
        std::env::set_var("FUIGO_NPM_LOCAL", "1");
        std::env::set_var("FUIGO_MANAGED_BY_NPM", "1");
        std::env::set_var(
            "npm_config_user_agent",
            "npm/10.2.0 node/v20.11.0 linux x64",
        );
    }
    assert!(is_npm_local_copy());
    assert_eq!(get_installer().await, None);
}

/// P30: an explicit `FUIGO_INSTALLER` still decides; unset/`0`/empty `FUIGO_NPM_LOCAL` is a global install.
#[tokio::test]
#[serial_test::serial]
async fn p30_explicit_installer_and_non_local_values_are_not_local() {
    let _g = InstallerEnvGuard::isolate();
    unsafe {
        std::env::set_var("FUIGO_NPM_LOCAL", "1");
        std::env::set_var("FUIGO_INSTALLER", "npm");
    }
    assert!(!is_npm_local_copy());
    assert_eq!(get_installer().await, Some("npm"));
    unsafe {
        std::env::remove_var("FUIGO_INSTALLER");
        std::env::set_var("FUIGO_NPM_LOCAL", "0");
    }
    assert!(!is_npm_local_copy());
    unsafe { std::env::set_var("FUIGO_NPM_LOCAL", "") };
    assert!(!is_npm_local_copy());
}

/// P30: `fuigo update` in a local copy says how to update it and installs nothing.
#[tokio::test]
#[serial_test::serial]
async fn p30_update_in_a_local_copy_prints_the_local_hint_and_does_nothing() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_NPM_LOCAL", "1") };
    assert!(
        NPM_LOCAL_UPDATE_HINT.contains("npm i fuigo@latest")
            && NPM_LOCAL_UPDATE_HINT.contains("npx fuigo@latest")
    );
    let mut uc = UpdateConfig {
        proxy_base_url: String::new(),
        auth_scope: String::new(),
        deployment_key: None,
        alpha_test_key: None,
        channel: "stable".to_string(),
        npm_registry: None,
    };
    let r = run_update(false, None, None, &mut uc, CliUpdateTrigger::UserCommand)
        .await
        .unwrap();
    assert_eq!(r, None);
}

/// P30: npm 11 prints `***` for UUID-looking path segments; such a root must not be used.
#[test]
fn p30_masked_or_empty_npm_root_is_not_usable() {
    assert!(root_is_usable("/usr/local/lib/node_modules"));
    assert!(root_is_usable(
        r"C:\Users\a\AppData\Roaming\npm\node_modules"
    ));
    assert!(!root_is_usable("/home/u/***/g/lib/node_modules"));
    assert!(!root_is_usable(""));
}

// ──────────────────────────────────────────────────────────────────────
// create_temp_npmrc — also env-var based (NPM_TOKEN), must run serially.
// ──────────────────────────────────────────────────────────────────────

/// P145 (Astra r1 #4): the token file is removed when its guard drops, so a cancelled npm call cannot leave it behind.
#[test]
#[serial_test::serial]
fn p145_temp_npmrc_is_removed_when_its_guard_drops() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "secret123") };
    let guard = create_temp_npmrc(None).unwrap().expect("file written");
    let path = guard.0.clone();
    assert!(path.exists());
    drop(guard);
    assert!(!path.exists(), "token file left behind: {}", path.display());
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_no_token_returns_none() {
    let _g = InstallerEnvGuard::isolate();
    let result = create_temp_npmrc(None).unwrap();
    assert!(result.is_none(), "no NPM_TOKEN must yield None");
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_empty_token_returns_none() {
    // An empty token is not a real token, so no file is written
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "") };
    let result = create_temp_npmrc(None).unwrap();
    assert!(result.is_none(), "empty NPM_TOKEN must yield None");
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_whitespace_only_token_returns_none() {
    // Whitespace-only is treated as empty after trim.
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "   \t\n  ") };
    let result = create_temp_npmrc(None).unwrap();
    assert!(result.is_none(), "whitespace NPM_TOKEN must yield None");
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_default_registry() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "secret123") };
    let path = create_temp_npmrc(None).unwrap().expect("file written");
    let body = std::fs::read_to_string(&path).unwrap();

    assert!(
        body.contains("registry.npmjs.org"),
        "default registry: {body}"
    );
    assert!(body.contains("_authToken=secret123"), "token: {body}");
    assert!(body.starts_with("//"), "must be // prefix: {body}");
    assert!(body.ends_with('\n'), "must end with newline: {body}");

    let _ = std::fs::remove_file(&path);
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_token_trimmed() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "  padded-token  ") };
    let path = create_temp_npmrc(None).unwrap().expect("file written");
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("_authToken=padded-token"),
        "token must be trimmed: {body}"
    );
    assert!(
        !body.contains("padded-token  "),
        "trailing whitespace must be stripped: {body}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_custom_registry_extracts_host_and_path() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "tok") };
    let path = create_temp_npmrc(Some("https://npm.example.com/repository/npm/"))
        .unwrap()
        .expect("file written");
    let body = std::fs::read_to_string(&path).unwrap();

    // Host and path must be preserved (trailing slash stripped per impl)
    assert!(
        body.contains("npm.example.com/repository/npm"),
        "registry host+path: {body}"
    );
    assert!(body.contains("_authToken=tok"));

    let _ = std::fs::remove_file(&path);
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_custom_registry_with_port() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "tok") };
    let path = create_temp_npmrc(Some("https://npm.example.com:8443/"))
        .unwrap()
        .expect("file written");
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("npm.example.com:8443"),
        "port must be preserved: {body}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_invalid_registry_url_falls_back_to_default() {
    // If the registry string doesn't parse as a URL, fall back to the public npm host so the auth token isn't silently lost
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "tok") };
    let path = create_temp_npmrc(Some("not a url"))
        .unwrap()
        .expect("file written");
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(
        body.contains("registry.npmjs.org"),
        "invalid URL falls back: {body}"
    );
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_file_perms_are_0600() {
    // The file contains an auth token, so it must be readable only by owner
    use std::os::unix::fs::PermissionsExt;
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "secret") };
    let path = create_temp_npmrc(None).unwrap().expect("file written");

    let perms = std::fs::metadata(&path).unwrap().permissions();
    let mode = perms.mode() & 0o777;
    assert_eq!(
        mode, 0o600,
        "npmrc must be 0600 to protect the auth token, got {mode:o}"
    );

    let _ = std::fs::remove_file(&path);
}

/// Audit S8-F3: the token file never goes to a predictable temp-dir path, so a symlink planted there is not followed,
/// and the file lives in an owner-only directory.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn s8_f3_temp_npmrc_does_not_follow_a_planted_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "s8f3-secret") };
    let victim_dir = tempfile::tempdir().unwrap();
    let victim = victim_dir.path().join("victim");
    std::fs::write(&victim, "untouched\n").unwrap();
    let planted = std::env::temp_dir().join(format!(".npmrc-{}-install", std::process::id()));
    let _ = std::fs::remove_file(&planted);
    std::os::unix::fs::symlink(&victim, &planted).unwrap();
    let result = create_temp_npmrc(None);
    let guard = result.unwrap().expect("file written");
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "untouched\n",
        "token written through a planted symlink"
    );
    assert_ne!(guard.0, planted);
    let parent = guard.0.parent().unwrap();
    assert_eq!(
        std::fs::metadata(parent).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(
        std::fs::read_to_string(&guard.0)
            .unwrap()
            .contains("s8f3-secret")
    );
    drop(guard);
    let _ = std::fs::remove_file(&planted);
}

#[test]
#[serial_test::serial]
fn test_create_temp_npmrc_unique_path_per_pid() {
    // Two parallel installs would clobber each other if the path didn't include the PID
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("NPM_TOKEN", "tok") };
    let path = create_temp_npmrc(None).unwrap().expect("file written");
    let pid = std::process::id().to_string();
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        name.contains(&pid),
        "filename should include PID: {name} (pid={pid})"
    );
    let _ = std::fs::remove_file(&path);
}

/// The user's own npm settings (prefix, proxy, CA) survive in the temp userconfig, and the token line comes last.
#[test]
#[serial_test::serial]
fn temp_npmrc_keeps_the_users_own_settings() {
    let _g = InstallerEnvGuard::isolate();
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.npmrc");
    std::fs::write(
        &user,
        "prefix=/opt/npm-global\nproxy=http://proxy.example:3128",
    )
    .unwrap();
    unsafe {
        std::env::set_var("NPM_CONFIG_USERCONFIG", &user);
        std::env::set_var("NPM_TOKEN", "tok-r9");
    }
    let guard = create_temp_npmrc(None).unwrap().expect("file written");
    let body = std::fs::read_to_string(&guard.0).unwrap();
    assert!(body.contains("prefix=/opt/npm-global\n"), "{body}");
    assert!(body.contains("proxy=http://proxy.example:3128\n"), "{body}");
    assert!(body.ends_with("/:_authToken=tok-r9\n"), "{body}");
    assert_eq!(
        std::fs::read_to_string(&user)
            .unwrap()
            .matches("tok-r9")
            .count(),
        0
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_reconcile_agent_leaves_a_regular_file_alone() {
    let (_dir, bin, downloads) = managed_layout();
    std::fs::write(downloads.join("grok-0.2.101-macos-aarch64"), "new").unwrap();
    std::os::unix::fs::symlink("../downloads/grok-0.2.101-macos-aarch64", bin.join("fuigo"))
        .unwrap();
    std::fs::write(bin.join("agent"), "user's own wrapper").unwrap();

    reconcile_agent_to_fuigo(&bin).await;

    assert!(!bin.join("agent").is_symlink());
    assert_eq!(
        std::fs::read_to_string(bin.join("agent")).unwrap(),
        "user's own wrapper"
    );
}

/// A local or npx copy refuses `update --alpha`, and must not save the channel on the way.
#[tokio::test]
#[serial_test::serial]
async fn local_copy_does_not_switch_the_shared_channel() {
    let _g = InstallerEnvGuard::isolate();
    unsafe { std::env::set_var("FUIGO_NPM_LOCAL", "1") };
    let mut cfg = UpdateConfig {
        proxy_base_url: String::new(),
        auth_scope: String::new(),
        deployment_key: None,
        alpha_test_key: None,
        channel: "stable".to_string(),
        npm_registry: None,
    };
    let saved = config::load_config().await.cli.channel;
    apply_channel_switch(Some("channel-not-saved"), &mut cfg).await;
    assert_eq!(cfg.channel, "stable");
    assert_eq!(config::load_config().await.cli.channel, saved);
}

#[test]
fn global_manager_is_read_from_the_launcher_or_the_binary_path() {
    use std::path::Path;
    assert_eq!(global_manager_from(Some("pnpm"), None), Some("pnpm"));
    assert_eq!(global_manager_from(Some(" Bun "), None), Some("bun"));
    assert_eq!(global_manager_from(Some("npm"), None), None);
    // The launcher's word wins over the path.
    assert_eq!(
        global_manager_from(
            Some("yarn"),
            Some(Path::new("/home/u/.local/share/pnpm/global/5/x"))
        ),
        Some("yarn")
    );
    for (path, want) in [
        (
            "/home/u/.local/share/pnpm/global/5/node_modules/fuigo/bin/fuigo",
            Some("pnpm"),
        ),
        (
            "/home/u/.bun/install/global/node_modules/fuigo/bin/fuigo",
            Some("bun"),
        ),
        (
            "/home/u/.config/yarn/global/node_modules/fuigo/bin/fuigo",
            Some("yarn"),
        ),
        (
            r"C:\Users\u\AppData\Local\pnpm\global\5\node_modules\fuigo\fuigo.exe",
            Some("pnpm"),
        ),
        (
            r"C:\Users\u\AppData\Local\Yarn\Data\global\node_modules\fuigo\fuigo.exe",
            Some("yarn"),
        ),
        ("/usr/lib/node_modules/fuigo/bin/fuigo", None),
    ] {
        assert_eq!(
            global_manager_from(None, Some(Path::new(path))),
            want,
            "{path}"
        );
    }
    let hint = other_manager_update_hint("pnpm", "fuigo@latest");
    assert!(
        hint.contains("pnpm add -g fuigo@latest") && !hint.contains("npm i -g"),
        "{hint}"
    );
    assert!(
        other_manager_update_hint("yarn", "fuigo@1.0.54").contains("yarn global add fuigo@1.0.54")
    );
    assert!(other_manager_update_hint("bun", "fuigo@alpha").contains("bun add -g fuigo@alpha"));
    assert_eq!(global_manager_from(Some("volta"), None), Some("volta"));
    assert!(
        other_manager_update_hint("volta", "fuigo@latest").contains("volta install fuigo@latest")
    );
}

// Windows-only. UNPROVEN: written on a host without Windows, so it has not been run. The kill-mid-copy case itself
// (a short exe after a kill) cannot be reproduced by a unit test and is not covered.
#[cfg(windows)]
#[tokio::test]
async fn windows_replace_exe_leaves_no_temp_and_keeps_dest_when_it_cannot_replace() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "new content").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "old content").unwrap();

    // Share-read only: neither a rename onto it nor a rename of it is allowed while this handle is open.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&dest)
        .unwrap();
    let outcome = windows_replace_exe(&src, &dest).await;
    drop(held);

    assert!(outcome.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"old content");
    let stray: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");

    windows_replace_exe(&src, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
}

// ──────────────────────────────────────────────────────────────────────
// windows_replace_exe — runs only on Windows CI
// ──────────────────────────────────────────────────────────────────────

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_creates_dest_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new-binary.exe");
    std::fs::write(&src, "new content").unwrap();
    let dest = dir.path().join("fuigo.exe");

    windows_replace_exe(&src, &dest).await.unwrap();

    assert!(dest.exists());
    assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_overwrites_unlocked_dest() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new-binary.exe");
    std::fs::write(&src, "new content").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "old content").unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_preserves_binary_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
    let src = dir.path().join("binary.exe");
    std::fs::write(&src, &body).unwrap();
    let dest = dir.path().join("fuigo.exe");

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), body);
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_cleans_stale_old_backup() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "new").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "current").unwrap();
    let old = dir.path().join("fuigo.exe.old");
    std::fs::write(&old, "stale-from-prior-update").unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    assert!(!old.exists(), "stale .old must be removed");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_no_filename_returns_err() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.exe");
    std::fs::write(&src, "data").unwrap();

    let bad_dest = dir.path().join("..");
    let err = windows_replace_exe(&src, &bad_dest).await.unwrap_err();
    assert!(format!("{err:#}").contains("no filename"), "error: {err:#}");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_locked_file_renames_aside() {
    // Simulate a running .exe: blocks writes but allows rename.
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x00000001;
    const FILE_SHARE_DELETE: u32 = 0x00000004;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "updated binary").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "running binary").unwrap();

    let _lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(&dest)
        .unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "updated binary");

    let old = dir.path().join("fuigo.exe.old");
    assert!(old.exists(), ".old must exist after rename fallback");
    drop(_lock);
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "running binary");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_rollback_on_copy_failure() {
    // No stale .old: the aside IS fuigo.exe.old, so this pins the non-diverted rollback branch (rename .old back onto dest)
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x00000001;
    const FILE_SHARE_DELETE: u32 = 0x00000004;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "updated binary").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "original").unwrap();

    // Dest locked like a running exe: blocks writes but allows rename.
    let _dest_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(&dest)
        .unwrap();
    // Exclusive src lock: both copies fail with a sharing violation, so the rename runs and the second copy triggers the rollback
    let _src_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&src)
        .unwrap();

    let result = windows_replace_exe(&src, &dest).await;
    drop(_src_lock);
    drop(_dest_lock);

    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(&dest).unwrap(),
        "original",
        "rollback must restore the original binary"
    );
    let old = dir.path().join("fuigo.exe.old");
    assert!(!old.exists(), "rollback must consume the .old aside");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_idempotent_same_content() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("binary.exe");
    std::fs::write(&src, "same content").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "same content").unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "same content");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_empty_binary() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("empty.exe");
    std::fs::write(&src, b"").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "non-empty").unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::metadata(&dest).unwrap().len(), 0);
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_locked_stale_old_does_not_block_update() {
    // A leftover .old can still be a running image (the session live during the previous update), which cannot be deleted
    // The rename must divert to a unique aside instead of failing on the locked name
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x00000001;
    const FILE_SHARE_DELETE: u32 = 0x00000004;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "updated binary").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "running binary").unwrap();
    let old = dir.path().join("fuigo.exe.old");
    std::fs::write(&old, "previous binary").unwrap();

    // No FILE_SHARE_DELETE: .old cannot be deleted or rename-replaced.
    let _old_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&old)
        .unwrap();
    // Dest locked like a running exe: blocks writes but allows rename.
    let _dest_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(&dest)
        .unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "updated binary");
    assert_eq!(
        std::fs::read_to_string(&old).unwrap(),
        "previous binary",
        "locked .old must be left in place"
    );
    let asides: Vec<std::path::PathBuf> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("fuigo.exe.old.") && n.ends_with(".old"))
        })
        .collect();
    assert_eq!(
        asides.len(),
        1,
        "dest must be renamed to a unique aside: {asides:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&asides[0]).unwrap(),
        "running binary"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_rollback_restores_from_diverted_aside() {
    // Copy failure after a divert must roll dest back from the unique aside, not the hardcoded .old (which still holds the locked image)
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x00000001;
    const FILE_SHARE_DELETE: u32 = 0x00000004;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "updated binary").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "running binary").unwrap();
    let old = dir.path().join("fuigo.exe.old");
    std::fs::write(&old, "previous binary").unwrap();

    // No FILE_SHARE_DELETE: .old survives the sweep and forces a divert.
    let _old_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&old)
        .unwrap();
    // Dest locked like a running exe: blocks writes but allows rename.
    let _dest_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(&dest)
        .unwrap();
    // Exclusive src lock: both copies fail with a sharing violation, so the rename sequence runs and the second copy triggers the rollback
    let _src_lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&src)
        .unwrap();

    let result = windows_replace_exe(&src, &dest).await;

    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(&dest).unwrap(),
        "running binary",
        "rollback must restore dest from the diverted aside"
    );
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "previous binary");
    let leftover_asides = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("fuigo.exe.old.") && name.ends_with(".old")
        })
        .count();
    assert_eq!(leftover_asides, 0, "rollback must consume the aside");
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_replace_exe_sweeps_accumulated_asides() {
    // Asides pile up while superseded sessions keep running
    // A later update must collect the no-longer-locked ones, but never another executable's leftovers
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.exe");
    std::fs::write(&src, "new").unwrap();
    let dest = dir.path().join("fuigo.exe");
    std::fs::write(&dest, "current").unwrap();
    let old = dir.path().join("fuigo.exe.old");
    std::fs::write(&old, "stale").unwrap();
    let aside_a = dir.path().join("fuigo.exe.old.1234-0.old");
    let aside_b = dir.path().join("fuigo.exe.old.1234-1.old");
    std::fs::write(&aside_a, "aside-a").unwrap();
    std::fs::write(&aside_b, "aside-b").unwrap();
    let agent_old = dir.path().join("agent.exe.old");
    std::fs::write(&agent_old, "agent-old").unwrap();

    windows_replace_exe(&src, &dest).await.unwrap();

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    assert!(!old.exists(), "legacy .old must be swept");
    assert!(!aside_a.exists(), "aside must be swept");
    assert!(!aside_b.exists(), "aside must be swept");
    assert!(
        agent_old.exists(),
        "other executables' leftovers must be untouched"
    );
}

#[cfg(unix)]
fn assert_decoded_executable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "decoded binary must be executable");
}
#[cfg(not(unix))]
fn assert_decoded_executable(_path: &std::path::Path) {}

#[tokio::test]
async fn download_and_decode_round_trips_each_codec() {
    use std::io::Write;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let payload = b"\x7fELF fuigo binary payload".to_vec();
    let zst = zstd::encode_all(&payload[..], 3).unwrap();
    let gz = {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&payload).unwrap();
        enc.finish().unwrap()
    };

    for (suffix, codec, body) in [("zst", Codec::Zstd, zst), ("gz", Codec::Gzip, gz)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/grok-1.2.3-linux-x86_64.{suffix}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("grok-1.2.3-linux-x86_64");
        let url = format!("{}/grok-1.2.3-linux-x86_64.{suffix}", server.uri());
        download_and_decode(&url, &dest, codec, false)
            .await
            .unwrap_or_else(|e| panic!("decode .{suffix}: {e}"));

        assert_eq!(
            std::fs::read(&dest).unwrap(),
            payload,
            ".{suffix} decode mismatch"
        );
        assert_decoded_executable(&dest);
    }
}

#[tokio::test]
async fn download_and_decode_errs_on_corrupt() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/grok-1.2.3-linux-x86_64.zst"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"not a zstd frame".to_vec()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("grok-1.2.3-linux-x86_64");
    let url = format!("{}/grok-1.2.3-linux-x86_64.zst", server.uri());
    let result = download_and_decode(&url, &dest, Codec::Zstd, false).await;

    assert!(
        result.is_err(),
        "a corrupt .zst must error so the caller falls back"
    );
    assert!(
        !dest.exists(),
        "no partial binary published from a bad decode"
    );
}

#[tokio::test]
async fn download_cli_artifact_falls_back_to_plain() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let payload = b"\x7fELF fuigo binary payload".to_vec();
    let server = MockServer::start().await; // only the plain object exists; .zst/.gz 404
    Mock::given(method("GET"))
        .and(path("/grok-1.2.3-linux-x86_64"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("grok-1.2.3-linux-x86_64");
    download_cli_artifact_from_gcs(&server.uri(), "grok-1.2.3-linux-x86_64", &dest, false)
        .await
        .expect("fall back to the plain binary when compressed forms are absent");

    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert_decoded_executable(&dest);
}

#[tokio::test]
async fn download_cli_artifact_prefers_compressed_over_plain() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let payload = b"\x7fELF fuigo binary payload".to_vec();
    let zst = zstd::encode_all(&payload[..], 3).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/grok-1.2.3-linux-x86_64.zst"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(zst))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/grok-1.2.3-linux-x86_64"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PLAIN sentinel".to_vec()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("grok-1.2.3-linux-x86_64");
    download_cli_artifact_from_gcs(&server.uri(), "grok-1.2.3-linux-x86_64", &dest, false)
        .await
        .expect("prefer the compressed sidecar when present");

    assert_eq!(
        std::fs::read(&dest).unwrap(),
        payload,
        "decoded compressed payload must win over the plain object"
    );
    assert_decoded_executable(&dest);
}

#[test]
fn cli_object_candidates_try_windows_exe_first() {
    assert_eq!(
        cli_object_candidates("grok-1.2.3-windows-x86_64", true),
        ["grok-1.2.3-windows-x86_64.exe", "grok-1.2.3-windows-x86_64"]
    );
    assert_eq!(
        cli_object_candidates("grok-1.2.3-linux-x86_64", false),
        ["grok-1.2.3-linux-x86_64"]
    );
}

/// The npm-installed binary lives under node_modules, so its canonicalized
/// path names the installer even with config wiped.
#[cfg(unix)]
#[test]
fn npm_entry_is_recognized_by_the_binary_location() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let native = root.join("lib/node_modules/fuigo/bin/fuigo-native");
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, "bin").unwrap();
    let path_entry = root.join("prefix-bin/fuigo");
    std::fs::create_dir_all(path_entry.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&native, &path_entry).unwrap();

    let resolved = dunce::canonicalize(&path_entry).unwrap();
    assert!(super::is_under_node_modules(&resolved));
    assert!(!super::is_under_node_modules(&root.join("home/bin/fuigo")));
}

/// P109: the GitHub Release must carry an asset under the exact name the gh-release installer asks
/// for, on every platform `detect_platform` can report. The release workflow lays the assets out with
/// scripts/release/github-release-assets.sh; this pins the installer's names to that script's table.
#[test]
fn gh_release_asset_names_match_release_layout_script() {
    const SCRIPT: &str = include_str!("../../../../scripts/release/github-release-assets.sh");
    // (npm platform the release workflow builds, os and arch `detect_platform` returns there)
    let table = [
        ("darwin-arm64", "macos", "aarch64"),
        ("darwin-x64", "macos", "x86_64"),
        ("linux-arm64", "linux", "aarch64"),
        ("linux-x64", "linux", "x86_64"),
        ("win32-arm64", "windows", "aarch64"),
        ("win32-x64", "windows", "x86_64"),
    ];
    for (npm_platform, os, arch) in table {
        let line = format!("{npm_platform}) asset_platform={os}-{arch} ;;");
        assert!(
            SCRIPT.contains(&line),
            "github-release-assets.sh must map {npm_platform} to {os}-{arch} (missing `{line}`)"
        );
        assert_eq!(
            super::gh_release_asset_name("1.0.21", os, arch),
            format!("fuigo-1.0.21-{os}-{arch}"),
        );
        // The script writes `fuigo-$VERSION-$asset_platform`.
        assert!(SCRIPT.contains(r#"cp "$raw" "$OUT/fuigo-$VERSION-$asset_platform""#));
    }
    assert_eq!(
        SCRIPT.matches(") asset_platform=").count(),
        table.len(),
        "the script maps a platform this test does not know"
    );
    // The platform this test runs on resolves to one of the six names.
    let (os, arch) = super::detect_platform().unwrap();
    assert!(table.iter().any(|(_, o, a)| *o == os && *a == arch));
}

#[test]
fn only_lasting_smoke_failures_latch_the_version() {
    assert!(
        SmokeTestFailure::NonZero {
            status: "1".into(),
            stderr: String::new(),
        }
        .latches_start_failure()
    );
    assert!(SmokeTestFailure::Spawn("os error 8".into()).latches_start_failure());
    assert!(!SmokeTestFailure::Timeout.latches_start_failure());
    assert!(!SmokeTestFailure::SpawnBusy("Text file busy".into()).latches_start_failure());
    assert!(
        !SmokeTestFailure::WrongVersion {
            found: "fuigo 1.0.49".into()
        }
        .latches_start_failure()
    );
}

/// W-SEC-14: `--version` must print the expected version (a leading `v` ignored) as a whole token.
#[cfg(unix)]
#[tokio::test]
async fn w_sec_14_smoke_test_checks_the_reported_version() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake");
    std::fs::write(
        &bin,
        "#!/bin/sh\nprintf 'fuigo 1.0.50 (abc1234) [stable]\\n\\033[2J'\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    smoke_test_binary(&bin, "1.0.50").await.unwrap();
    smoke_test_binary(&bin, "v1.0.50").await.unwrap();
    match smoke_test_binary(&bin, "1.0.5").await {
        Err(SmokeTestFailure::WrongVersion { found }) => {
            assert!(found.starts_with("fuigo 1.0.50"), "{found}");
            assert!(
                !found.contains('\u{1b}'),
                "control characters are dropped: {found:?}"
            );
        }
        other => panic!("a prefix is not the version: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn smoke_test_of_a_missing_binary_is_a_latching_spawn_failure() {
    let dir = tempfile::tempdir().unwrap();
    let err = smoke_test_binary(&dir.path().join("nope"), "1.0.50")
        .await
        .expect_err("missing binary cannot start");
    assert!(matches!(err, SmokeTestFailure::Spawn(_)), "{err:?}");
    assert!(err.latches_start_failure());
}

/// audit S8-F12: two builds of equal size are not "the same file".
#[test]
fn s8_f12_same_file_content_compares_bytes_not_just_length() {
    let dir = std::env::temp_dir().join(format!("s8f12-same-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
    std::fs::write(&a, vec![1u8; 100_000]).unwrap();
    std::fs::write(&b, vec![1u8; 100_000]).unwrap();
    let mut other = vec![1u8; 100_000];
    other[99_999] = 2;
    std::fs::write(&c, other).unwrap();
    let (same, different, missing) = (
        same_file_content(&a, &b),
        same_file_content(&a, &c),
        same_file_content(&a, &dir.join("nope")),
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert!(same, "identical bytes are the same");
    assert!(
        !different,
        "equal length with different content is not the same"
    );
    assert!(!missing);
}

/// audit S8-F12: a completions destination that is a symlink is not written through.
#[cfg(unix)]
#[tokio::test]
async fn s8_f12_completion_write_does_not_follow_a_symlink() {
    let dir = std::env::temp_dir().join(format!("s8f12-comp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let victim = dir.join("victim");
    std::fs::write(&victim, b"keep me").unwrap();
    let link = dir.join("fuigo.fish");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    let fresh = dir.join("fresh.fish");
    write_completion_file(&link, b"completions").await;
    write_completion_file(&fresh, b"completions").await;
    let (victim_after, fresh_after, leftovers) = (
        std::fs::read(&victim).unwrap(),
        std::fs::read(&fresh).unwrap(),
        std::fs::read_dir(&dir).unwrap().count(),
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        victim_after, b"keep me",
        "the symlink target must be untouched"
    );
    assert_eq!(fresh_after, b"completions");
    assert_eq!(leftovers, 3, "no temp file may be left behind");
}

/// Review L26: a completions symlink that points at a file inside the user's home is written through (the link stays),
/// as dotfile managers need.
#[cfg(unix)]
#[tokio::test]
async fn l26_a_symlink_into_the_home_folder_is_written_through() {
    let home = tempfile::tempdir().unwrap();
    let dotfiles = home.path().join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let real = dotfiles.join("fuigo.fish");
    std::fs::write(&real, b"old").unwrap();
    let link = home.path().join("fuigo.fish");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let marker = home.path().join("warned");
    write_completion_file_in(&link, b"new completions", home.path(), &marker).await;
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link stays a link"
    );
    assert_eq!(std::fs::read(&real).unwrap(), b"new completions");
    assert!(!marker.exists(), "nothing to warn about");
    assert_eq!(
        std::fs::read_dir(&dotfiles).unwrap().count(),
        1,
        "no temp file left behind"
    );
}

/// Review L26: a symlink to a file outside the home folder is left alone, and the user is told once, not on every update.
#[cfg(unix)]
#[tokio::test]
async fn l26_a_symlink_outside_the_home_folder_warns_once() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let victim = elsewhere.path().join("victim");
    std::fs::write(&victim, b"keep me").unwrap();
    let link = home.path().join("fuigo.fish");
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    let marker = home.path().join("warned");
    write_completion_file_in(&link, b"new", home.path(), &marker).await;
    let after_first = std::fs::read_to_string(&marker).unwrap_or_default();
    write_completion_file_in(&link, b"new", home.path(), &marker).await;
    let after_second = std::fs::read_to_string(&marker).unwrap_or_default();
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        b"keep me",
        "the target outside home is untouched"
    );
    assert_eq!(
        after_first.lines().count(),
        1,
        "the first update records the warning"
    );
    assert_eq!(
        after_second, after_first,
        "the second update does not warn again"
    );
    let other = home.path().join("other.fish");
    std::os::unix::fs::symlink(&victim, &other).unwrap();
    write_completion_file_in(&other, b"new", home.path(), &marker).await;
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        2,
        "each file is told about once"
    );
}

/// Review L24: a base that does not publish the per-binary digest is refused with an error that names the file to
/// publish.
#[tokio::test]
async fn l24_a_missing_digest_error_names_the_file_to_publish() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("fuigo-9.9.9-test");
    std::fs::write(&binary, b"binary").unwrap();
    let err = verify_internal_download(
        "https://digest-test.invalid/base",
        "fuigo-9.9.9-test",
        &binary,
    )
    .await
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("must publish `fuigo-9.9.9-test.sha256`"),
        "{msg}"
    );
    assert!(msg.contains("RELEASE.md"), "{msg}");
}

/// R-96 (1): under a group-writable umask the staging dir is still `0700`, and a group-writable parent of ours is
/// tightened. The check runs in a child test process so the umask never leaks into parallel tests.
#[cfg(unix)]
#[test]
fn r96_staging_dir_is_private_under_a_group_writable_umask() {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "umask 002 && exec \"$0\" --ignored --test-threads=1 r96_staging_dir_mode_in_child",
        ])
        .arg(&exe)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child run failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "run by r96_staging_dir_is_private_under_a_group_writable_umask under umask 002"]
async fn r96_staging_dir_mode_in_child() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    // Proof the umask is group-writable: a plain directory gets 0775.
    let downloads = dir.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&downloads), 0o775);
    let staged = staging_path(&downloads.join("fuigo-1.2.3")).await.unwrap();
    assert_eq!(
        mode(staged.parent().unwrap()),
        0o700,
        "staging dir must be 0700"
    );
    assert_eq!(
        mode(&downloads),
        0o755,
        "a group-writable parent of ours loses its group/other write bits"
    );
}

/// R-96 follow-up: root may stage under a parent another user owns (`sudo fuigo update` with a kept HOME, root in a
/// container); a non-root caller still may not.
#[cfg(unix)]
#[test]
fn r96_root_may_stage_under_a_parent_it_does_not_own() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    // As root, hand the parent to another uid; as anyone else the chown fails and the owner is already not root.
    let _ = std::os::unix::fs::chown(dir.path(), Some(54_321), None);
    let owner = std::fs::metadata(dir.path()).unwrap().uid();
    assert_ne!(owner, 0, "the parent must be owned by a non-root uid");
    secure_staging_parent_as(dir.path(), Some(0)).expect("root skips the owner check");
    let err = secure_staging_parent_as(dir.path(), Some(owner + 1)).unwrap_err();
    assert!(err.to_string().contains("not owned by you"), "{err}");
}

/// R-96 (1)(2): a taken staging name (a leftover dir, a file, or a planted symlink) is skipped, never used or
/// deleted, and the next free name is created instead of failing the update.
#[cfg(unix)]
#[tokio::test]
async fn r96_staging_skips_taken_names_and_never_uses_a_planted_entry() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("fuigo-1.2.3");
    let elsewhere = tempfile::tempdir().unwrap();
    // Learn this process's next sequence number from one name, then take the next few names.
    let probe = unique_temp_sibling(&dest, "tmp");
    let probe = probe.file_name().unwrap().to_string_lossy().into_owned();
    let prefix = format!("fuigo-1.2.3.{}-", std::process::id());
    let seq: u64 = probe
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix(".tmp"))
        .unwrap()
        .parse()
        .unwrap();
    let mut planted = Vec::new();
    for (i, n) in (seq + 1..=seq + 9).enumerate() {
        let p = dir.path().join(format!("{prefix}{n}.tmp"));
        match i % 3 {
            0 => std::fs::create_dir(&p).unwrap(),
            1 => std::fs::write(&p, b"leftover").unwrap(),
            _ => std::os::unix::fs::symlink(elsewhere.path(), &p).unwrap(),
        }
        planted.push(p);
    }
    let staged = staging_path(&dest).await.unwrap();
    let staging_dir = staged.parent().unwrap().to_path_buf();
    assert!(!planted.contains(&staging_dir), "a planted entry was used");
    assert!(
        std::fs::symlink_metadata(&staging_dir).unwrap().is_dir(),
        "staging dir must be a real directory"
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    for p in &planted {
        assert!(
            std::fs::symlink_metadata(p).is_ok(),
            "{} was removed",
            p.display()
        );
    }
}

#[test]
fn an_unknown_global_manager_is_not_npm_and_gets_a_generic_hint() {
    use std::path::Path;
    assert_eq!(global_manager_from(Some("nix"), None), Some("other"));
    assert_eq!(global_manager_from(Some("NPM"), None), None);
    // An empty value is no value: the path still decides.
    assert_eq!(
        global_manager_from(
            Some(""),
            Some(Path::new(
                "/home/u/.local/share/pnpm/global/5/node_modules/fuigo/bin/fuigo"
            ))
        ),
        Some("pnpm")
    );
    assert_eq!(
        global_manager_from(
            None,
            Some(Path::new(
                "/home/u/.volta/tools/image/packages/fuigo/lib/node_modules/fuigo/bin/fuigo"
            ))
        ),
        Some("volta")
    );
    let hint = other_manager_update_hint("other", "fuigo@latest");
    assert!(
        hint.contains("package manager you installed it with") && !hint.contains("npm i -g"),
        "{hint}"
    );
}

/// The npm launcher runs `~/.fuigo/bin/fuigo` (a link to `fuigo-<ver>`, a copy on Windows), whose path names no manager;
/// the stamp it writes there does, for the version it installed.
#[cfg(unix)]
#[test]
fn the_launchers_binary_is_traced_to_its_package_through_the_stamp() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let versioned = bin.join("fuigo-1.0.54");
    std::fs::write(&versioned, b"x").unwrap();
    let link = bin.join("fuigo");
    std::os::unix::fs::symlink("fuigo-1.0.54", &link).unwrap();
    let stamp = |version: &str, dir: &str| {
        std::fs::write(
            bin.join(".fuigo-npm-stamp"),
            serde_json::json!([version, dir, "1:2"]).to_string(),
        )
        .unwrap();
    };
    let manager = |exe: &std::path::Path, bin: &std::path::Path| {
        launcher_stamp_package_dir(exe, bin, "1.0.54")
            .as_deref()
            .and_then(manager_in_path)
    };
    stamp(
        "1.0.54",
        "/home/u/.local/share/pnpm/global/5/.pnpm/fuigo@1.0.54/node_modules/fuigo/bin",
    );
    assert_eq!(manager(&versioned, &bin), Some("pnpm"));
    assert_eq!(manager(&link, &bin), Some("pnpm"), "macOS reports the link");
    // Another version's stamp, an npm global's stamp, or a binary outside the home's bin dir: no manager.
    let elsewhere = tempfile::tempdir().unwrap();
    assert_eq!(manager(&versioned, elsewhere.path()), None);
    stamp(
        "1.0.53",
        "/home/u/.bun/install/global/node_modules/fuigo/bin",
    );
    assert_eq!(manager(&versioned, &bin), None);
    stamp("1.0.54", "/usr/lib/node_modules/fuigo/bin");
    assert_eq!(manager(&versioned, &bin), None);
}

/// A copy a killed update left beside the exe is swept; a live updater's copy, `.old` asides and other names stay.
#[tokio::test]
async fn exe_copies_a_dead_updater_left_are_swept() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("fuigo.exe");
    let make = |name: String| {
        let p = dir.path().join(name);
        std::fs::write(&p, b"x").unwrap();
        p
    };
    // No process ever has this id.
    let dead = 99_999_999u32;
    let stray = make(format!("fuigo.exe.{dead}-0.tmp"));
    let keep = [
        make(format!("fuigo.exe.{}-1.tmp", std::process::id())),
        make("fuigo.exe.backup.tmp".to_string()),
        make(format!("fuigo.exe.old.{dead}-0.old")),
        make(format!("other.exe.{dead}-0.tmp")),
        make("fuigo.exe".to_string()),
    ];
    sweep_stale_exe_temps(&dest).await;
    assert!(!stray.exists());
    for p in keep {
        assert!(p.exists(), "{}", p.display());
    }
}
