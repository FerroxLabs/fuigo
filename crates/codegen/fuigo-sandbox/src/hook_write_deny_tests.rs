use super::*;

#[test]
fn revalidate_refuses_replaced_directory() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-id-race-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let id = capture_path_identity(&hooks).unwrap();
    revalidate_path_identity(&id).unwrap();

    let moved = root.join("hooks-old");
    std::fs::rename(&hooks, &moved).unwrap();
    std::fs::create_dir_all(&hooks).unwrap();

    let err = revalidate_path_identity(&id).unwrap_err();
    assert!(
        matches!(err, HookWriteDenyError::IdentityChanged { .. }),
        "expected IdentityChanged, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn revalidate_refuses_symlink_swap() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-id-symlink-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let id = capture_path_identity(&hooks).unwrap();

    let moved = root.join("hooks-old");
    std::fs::rename(&hooks, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &hooks).unwrap();

    let err = revalidate_path_identity(&id).unwrap_err();
    assert!(
        matches!(
            err,
            HookWriteDenyError::Symlink { .. } | HookWriteDenyError::IdentityChanged { .. }
        ),
        "expected symlink/identity error, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn capture_refuses_hardlinked_regular_file() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-hardlink-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let reg = root.join("hooks-paths");
    let alias = root.join("hooks-paths-alias");
    std::fs::write(&reg, b"").unwrap();
    std::fs::hard_link(&reg, &alias).unwrap();

    let err = capture_path_identity(&reg).unwrap_err();
    assert!(
        matches!(err, HookWriteDenyError::HardLink { nlink, .. } if nlink >= 2),
        "expected HardLink, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(target_os = "linux")]
fn revalidate_rejects_late_json_file_after_plan_capture() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-late-json-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("keep.json"), b"{}").unwrap();
    let sources = [GlobalHookSource {
        path: hooks.clone(),
        kind: fuigo_config::GlobalHookSourceKind::HookDirectory,
    }];
    let plan = build_bwrap_plan(&sources).expect("plan");
    revalidate_plan(&plan).expect("stable");

    // Late insert after capture (hardlinked alias also exercises nlink).
    let late = hooks.join("late.json");
    let alias = root.join("late-alias.json");
    std::fs::write(&late, b"{}").unwrap();
    std::fs::hard_link(&late, &alias).unwrap();

    let err = revalidate_plan(&plan).unwrap_err();
    // Config validation (wrapped into Resolve via From) can catch the late hardlinked JSON before the typed HardLink/JsonSnapshotChanged checks
    assert!(
        matches!(
            err,
            HookWriteDenyError::JsonSnapshotChanged { .. }
                | HookWriteDenyError::HardLink { .. }
                | HookWriteDenyError::Resolve(_)
        ),
        "expected snapshot/hardlink/resolve failure, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hardlinked_discovery_json_under_hooks_dir_refused() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-hl-json-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let hooks = root.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let active = hooks.join("active.json");
    let alias = hooks.join("alias.json");
    std::fs::write(&active, b"{}").unwrap();
    std::fs::hard_link(&active, &alias).unwrap();
    let sources = [GlobalHookSource {
        path: hooks,
        kind: fuigo_config::GlobalHookSourceKind::HookDirectory,
    }];
    let err = fuigo_config::validated_hook_json_files_for_sources(&sources).unwrap_err();
    assert!(matches!(
        err,
        fuigo_config::GlobalHookSourceError::HardLinkedHookFile { .. }
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reject_hardlinked_files_on_registry_source() {
    let root = std::env::temp_dir().join(format!(
        "fuigo-hl-src-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("hooks")).unwrap();
    let reg = root.join("hooks-paths");
    let alias = root.join("alias");
    std::fs::write(&reg, b"").unwrap();
    std::fs::hard_link(&reg, &alias).unwrap();

    let sources = [GlobalHookSource {
        path: reg,
        kind: fuigo_config::GlobalHookSourceKind::RegistryFile,
    }];
    let err = reject_hardlinked_files(&sources).unwrap_err();
    assert!(matches!(err, HookWriteDenyError::HardLink { .. }));
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
thread_local! {
    /// The Remote slot sits on a mount that shows one fixed mode (drvfs, vfat, some network mounts).
    pub(super) static MODELESS_MOUNT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_os = "linux")]
pub(super) fn show_fixed_mount_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(target_os = "linux")]
fn remote_slot_plan(home: &Path) -> Result<HookWriteDenyBwrapPlan, HookWriteDenyError> {
    match prepare_hook_write_deny(&ProfileName::Workspace)? {
        HookWriteDenyPrepare::Plan(plan) => {
            assert_eq!(fuigo_home(), home);
            Ok(plan)
        }
        HookWriteDenyPrepare::NotRequired => panic!("the workspace profile enforces the plan"),
    }
}

#[cfg(target_os = "linux")]
fn remote_slot_mode(home: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(home.join(fuigo_config::REMOTE_PAIRING_DIR))
        .unwrap()
        .mode()
        & 0o7777
}

#[cfg(target_os = "linux")]
fn binds_remote_slot(plan: &HookWriteDenyBwrapPlan, home: &Path) -> bool {
    let remote = home.join(fuigo_config::REMOTE_PAIRING_DIR);
    plan.leaves.iter().any(|leaf| leaf.path == remote)
}

/// R-396(1): with Remote off, a setgid FUIGO_HOME gives the new slot 02700; the start must not fail.
#[cfg(target_os = "linux")]
#[test]
fn remote_slot_in_a_setgid_home_is_created_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "hook_write_deny::tests::remote_slot_in_a_setgid_home_is_created_owner_only",
    ) else {
        return;
    };
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o2700)).unwrap();
    let plan = remote_slot_plan(&home).expect("a setgid home must not stop the sandbox");
    assert_eq!(remote_slot_mode(&home), 0o700);
    assert!(binds_remote_slot(&plan, &home));
}

/// R-396(1): a pre-existing 0755 `remote/` owned by this user is accepted and still bound read-only.
#[cfg(target_os = "linux")]
#[test]
fn remote_slot_preexisting_0755_is_accepted_and_bound() {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "hook_write_deny::tests::remote_slot_preexisting_0755_is_accepted_and_bound",
    ) else {
        return;
    };
    let remote = home.join(fuigo_config::REMOTE_PAIRING_DIR);
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(&remote)
        .unwrap();
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plan = remote_slot_plan(&home).expect("a 0755 slot must not stop the sandbox");
    assert_eq!(remote_slot_mode(&home), 0o755);
    assert!(binds_remote_slot(&plan, &home));
}

/// R-396(1): on a mount that cannot show 0700 the created slot is accepted and still bound read-only.
#[cfg(target_os = "linux")]
#[test]
fn remote_slot_on_a_mount_without_modes_is_accepted_and_bound() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "hook_write_deny::tests::remote_slot_on_a_mount_without_modes_is_accepted_and_bound",
    ) else {
        return;
    };
    MODELESS_MOUNT.set(true);
    let plan = remote_slot_plan(&home);
    MODELESS_MOUNT.set(false);
    let plan = plan.expect("a mount without modes must not stop the sandbox");
    assert_eq!(remote_slot_mode(&home), 0o755);
    assert!(binds_remote_slot(&plan, &home));
}

/// R-396(1): with Remote off a symlinked or non-directory slot is only a warning; with Remote on it stops the plan.
#[cfg(target_os = "linux")]
#[test]
fn remote_slot_problems_warn_while_remote_is_off_and_stop_when_on() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "hook_write_deny::tests::remote_slot_problems_warn_while_remote_is_off_and_stop_when_on",
    ) else {
        return;
    };
    let remote = home.join(fuigo_config::REMOTE_PAIRING_DIR);
    let elsewhere = home.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    for planted in ["symlink", "file"] {
        match planted {
            "symlink" => std::os::unix::fs::symlink(&elsewhere, &remote).unwrap(),
            _ => std::fs::write(&remote, b"not a folder").unwrap(),
        }
        // SAFETY: this test runs alone in its own process (fresh_process_home).
        unsafe { std::env::remove_var("FUIGO_REMOTE") };
        let plan = remote_slot_plan(&home).unwrap_or_else(|error| {
            panic!("Remote off, {planted} slot stopped the sandbox: {error}")
        });
        assert!(!binds_remote_slot(&plan, &home), "{planted}");
        // SAFETY: as above.
        unsafe { std::env::set_var("FUIGO_REMOTE", "1") };
        assert!(
            remote_slot_plan(&home).is_err(),
            "Remote on, {planted} slot"
        );
        std::fs::remove_file(&remote).unwrap();
    }
    // SAFETY: as above.
    unsafe { std::env::remove_var("FUIGO_REMOTE") };
}

/// The server configs are made only for a profile that write-denies them, are bound from the start, and a linked one is
/// a warning, never a refusal.
#[cfg(target_os = "linux")]
#[test]
fn server_configs_are_seeded_and_bound_only_with_the_sandbox_on() {
    let Some(home) = fuigo_test_support::env::fresh_process_home(
        "hook_write_deny::tests::server_configs_are_seeded_and_bound_only_with_the_sandbox_on",
    ) else {
        return;
    };
    let lsp = home.join("lsp.json");
    for profile in [ProfileName::Off, ProfileName::Devbox] {
        let plan = prepare_hook_write_deny(&profile).unwrap();
        assert!(matches!(plan, HookWriteDenyPrepare::NotRequired));
        assert!(!lsp.exists(), "{profile}");
    }
    let plan = remote_slot_plan(&home).unwrap();
    for name in fuigo_config::SPAWN_CONFIG_FILENAMES {
        let path = home.join(name);
        assert!(plan.leaves.iter().any(|leaf| leaf.path == path), "{name}");
    }
    std::fs::remove_file(&lsp).unwrap();
    std::os::unix::fs::symlink(home.join("dotfiles.json"), &lsp).unwrap();
    remote_slot_plan(&home).expect("a linked server config must not stop the sandbox");
    let warnings = crate::sandbox_config_warnings();
    assert!(
        warnings.iter().any(|w| w.contains("lsp.json")),
        "{warnings:?}"
    );
}
