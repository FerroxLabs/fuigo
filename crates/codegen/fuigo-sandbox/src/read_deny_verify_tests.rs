use super::*;
use crate::ProfileName;
use crate::test_util::skip_if_host_hook_write_deny_unresolvable;
use std::path::PathBuf;

fn temp_workspace(tag: &str, toml_body: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let ws = std::env::temp_dir().join(format!("fuigo-rdv-{tag}-{}-{nanos}", std::process::id()));
    let fuigo = ws.join(".fuigo");
    std::fs::create_dir_all(&fuigo).unwrap();
    std::fs::write(fuigo.join(fuigo_config::SANDBOX_CONFIG_FILENAME), toml_body).unwrap();
    ws
}

fn temp_workspace_with_secret_deny(tag: &str) -> PathBuf {
    temp_workspace(
        tag,
        "[profiles.readdeny]\nextends = \"workspace\"\ndeny = [\"secret.pem\"]\n",
    )
}

fn profile() -> ProfileName {
    ProfileName::Custom("readdeny".to_string())
}

#[test]
fn readable_deny_path_fails_verification() {
    if skip_if_host_hook_write_deny_unresolvable() {
        return;
    }
    let ws = temp_workspace_with_secret_deny("readable");
    std::fs::write(ws.join("secret.pem"), "top-secret").unwrap();
    let err =
        verify_resolved_read_deny_masks(&profile(), &ws).expect_err("readable path must fail");
    assert!(err.contains("secret.pem"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn missing_placeholder_fails_verification() {
    if skip_if_host_hook_write_deny_unresolvable() {
        return;
    }
    let ws = temp_workspace_with_secret_deny("missing");
    let err =
        verify_resolved_read_deny_masks(&profile(), &ws).expect_err("missing mount must fail");
    assert!(
        err.contains("no placeholder mount"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn live_socket_at_deny_path_fails_verification() {
    if skip_if_host_hook_write_deny_unresolvable() {
        return;
    }
    let ws = temp_workspace_with_secret_deny("socket");
    let _listener = std::os::unix::net::UnixListener::bind(ws.join("secret.pem")).unwrap();
    let err = verify_resolved_read_deny_masks(&profile(), &ws).expect_err("live socket must fail");
    assert!(err.contains("live socket"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn no_access_path_on_writable_mount_fails_verification() {
    if skip_if_host_hook_write_deny_unresolvable() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let ws = temp_workspace_with_secret_deny("masked");
    let path = ws.join("secret.pem");
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let err = verify_resolved_read_deny_masks(&profile(), &ws)
        .expect_err("mode-000 path on a writable mount must fail");
    assert!(
        err.contains("not the mountpoint") || err.contains("not read-only"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn mountinfo_parser_decodes_paths_and_reads_per_mount_flags() {
    let entry = parse_mountinfo_entry(
        r"42 31 8:1 /source /tmp/deny\040target ro,nosuid,nodev shared:7 - ext4 /dev/sda rw",
    )
    .expect("parse mountinfo row");
    assert_eq!(
        entry,
        MountInfoEntry {
            id: 42,
            mountpoint: PathBuf::from("/tmp/deny target"),
            is_read_only: true,
        }
    );
}

#[test]
fn mountinfo_parser_rejects_invalid_escape() {
    let err = parse_mountinfo_entry(r"42 31 8:1 /source /tmp/deny\09x rw - ext4 /dev/sda rw")
        .expect_err("invalid mountinfo escape must fail closed");
    assert!(
        err.contains("invalid mountinfo escape"),
        "unexpected error: {err}"
    );
}

#[test]
fn exact_read_only_mount_rejects_symlink() {
    let parent = temp_parent("exact-mount-symlink");
    let target = parent.join("target");
    std::fs::create_dir(&target).unwrap();
    let alias = parent.join("data");
    std::os::unix::fs::symlink(&target, &alias).unwrap();

    let err = verify_exact_read_only_mount(&alias, &mut MountTable::new(&read_mountinfo))
        .expect_err("symlink must not be a mountpoint");
    assert!(err.contains("symlink"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn data_mount_entry_requires_exact_read_only_mountpoint() {
    let cases = [
        (
            Path::new("/readonly/data"),
            MountInfoEntry {
                id: 42,
                mountpoint: PathBuf::from("/readonly"),
                is_read_only: true,
            },
            Some("not the mountpoint"),
        ),
        (
            Path::new("/data"),
            MountInfoEntry {
                id: 42,
                mountpoint: PathBuf::from("/data"),
                is_read_only: false,
            },
            Some("not read-only"),
        ),
        (
            Path::new("/data"),
            MountInfoEntry {
                id: 42,
                mountpoint: PathBuf::from("/real/data"),
                is_read_only: true,
            },
            Some("not the mountpoint"),
        ),
        (
            Path::new("/data"),
            MountInfoEntry {
                id: 42,
                mountpoint: PathBuf::from("/data"),
                is_read_only: true,
            },
            None,
        ),
    ];

    for (path, entry, expected_error) in cases {
        let result = verify_exact_read_only_mount_entry(path, 42, &[entry]);
        match expected_error {
            Some(expected) => {
                let err = result.expect_err("forged /data mount must fail");
                assert!(err.contains(expected), "unexpected error: {err}");
            }
            None => result.expect("exact read-only /data mountpoint must pass"),
        }
    }
}

#[test]
fn empty_deny_set_fails_without_sentinel_mount() {
    let ws = temp_workspace(
        "empty",
        "[profiles.netempty]\nextends = \"devbox\"\nrestrict_network = true\n",
    );
    let err = verify_read_deny_enforced(&ProfileName::Custom("netempty".to_string()), &ws)
        .expect_err("empty deny set must not pass without the sentinel mount");
    assert!(err.contains("sentinel"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&ws);
}

fn temp_parent(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "fuigo-sentinel-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A symlink sentinel must be rejected at the `O_NOFOLLOW` open, before the target's filesystem is ever consulted.
/// A link to an existing read-only filesystem (the spoof) then fails exactly like a link to any other directory.
#[test]
fn symlinked_sentinel_is_rejected_and_replaced() {
    let parent = temp_parent("symlink");
    let target = parent.join("target-dir");
    std::fs::create_dir_all(&target).unwrap();
    let sentinel = parent.join(SENTINEL_DIR_NAME);
    std::os::unix::fs::symlink(&target, &sentinel).unwrap();

    let err = verify_sentinel_under(&parent).expect_err("symlink sentinel must be rejected");
    assert!(
        err.contains("without following symlinks"),
        "unexpected error: {err}"
    );

    // Creation must replace the symlink with a real directory
    // A plain create_dir_all would silently keep the symlink and bwrap would mount its target
    let ensured = ensure_sentinel_dir_under(&parent).expect("ensure replaces the symlink");
    let meta = std::fs::symlink_metadata(&ensured).unwrap();
    assert!(
        meta.file_type().is_dir() && !meta.file_type().is_symlink(),
        "sentinel must be a real directory after ensure"
    );
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn plain_directory_sentinel_is_rejected() {
    let parent = temp_parent("plaindir");
    ensure_sentinel_dir_under(&parent).expect("create plain sentinel dir");
    let err = verify_sentinel_under(&parent).expect_err("plain directory must be rejected");
    assert!(
        err.contains("not a read-only mount"),
        "unexpected error: {err}"
    );
    let _ = std::fs::remove_dir_all(&parent);
}

/// A user's explicit deny at a well-known runtime-socket path in a profile with restrict_network=false must use strict placeholder verification.
/// The per-spawn child network filter is not installed there, so the lenient socket arm would silently drop the user's read-deny.
/// Strictness makes this fail outside a genuine re-exec whether the host endpoint is absent (no placeholder mount) or a live socket.
#[test]
fn user_socket_deny_stays_strict_without_restrict_network() {
    if skip_if_host_hook_write_deny_unresolvable() {
        return;
    }
    let ws = temp_workspace(
        "user-sock",
        "[profiles.socknorestrict]\nextends = \"workspace\"\nrestrict_network = false\n\
         deny = [\"/var/run/docker.sock\"]\n",
    );
    let err =
        verify_resolved_read_deny_masks(&ProfileName::Custom("socknorestrict".to_string()), &ws)
            .expect_err("explicit socket deny must stay strict without restrict_network");
    assert!(err.contains("docker.sock"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&ws);
}

/// Auto runtime-socket denials tolerate a socket that appeared after the launch-time plan and a vanished endpoint.
/// But a placeholder must satisfy the same durable mount invariant as every other accepted strict deny target.
#[test]
fn runtime_socket_arm_tolerates_only_live_or_missing_endpoints() {
    use std::os::unix::fs::PermissionsExt;
    let mounts = &mut MountTable::new(&read_mountinfo);
    let dir = temp_parent("sock-arm");
    let sock = dir.join("api.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    verify_runtime_socket_deny(&sock, mounts).expect("live socket must not refuse startup");
    verify_runtime_socket_deny(&dir.join("missing.sock"), mounts)
        .expect("absent endpoint tolerated");
    let alias = dir.join("alias.sock");
    std::os::unix::fs::symlink(&sock, &alias).unwrap();
    let err =
        verify_runtime_socket_deny(&alias, mounts).expect_err("runtime socket symlink must fail");
    assert!(err.contains("symlink"), "unexpected error: {err}");
    let masked = dir.join("masked");
    std::fs::write(&masked, "").unwrap();
    std::fs::set_permissions(&masked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let err = verify_runtime_socket_deny(&masked, mounts)
        .expect_err("plain mode-000 runtime path must not count as a mounted placeholder");
    assert!(
        err.contains("not the mountpoint"),
        "unexpected error: {err}"
    );
    let exposed = dir.join("exposed");
    std::fs::write(&exposed, "x").unwrap();
    let err = verify_runtime_socket_deny(&exposed, mounts).expect_err("exposed content must fail");
    assert!(err.contains("exposed"), "unexpected error: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The verdict as a separate read and a whole-list scan per path gives it.
fn verdict_reading_per_path(
    path: &Path,
    read: &dyn Fn() -> Result<Vec<MountInfoEntry>, String>,
) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};

    let shown = path.display();
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("read-deny path {shown} has no placeholder mount: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "read-deny path {shown} is a symlink, not a placeholder mount"
        ));
    }
    if meta.file_type().is_socket() {
        return Err(format!("read-deny path {shown} is still a live socket"));
    }
    if meta.permissions().mode() & 0o7777 != 0 {
        return Err(format!(
            "read-deny path {shown} is not a no-access placeholder"
        ));
    }
    let target = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("read-deny path {shown} could not be opened: {e}"))?;
    let mount_id = fd_mount_id(target.as_raw_fd(), path)?;
    let entries = read()?;
    match entries
        .iter()
        .rev()
        .find(|entry| entry.id == mount_id && entry.mountpoint == path)
    {
        None => Err(format!(
            "read-deny path {shown} is not the mountpoint for its visible mount"
        )),
        Some(entry) if !entry.is_read_only => {
            Err(format!("read-deny path {shown} mount is not read-only"))
        }
        Some(_) => Ok(()),
    }
}

fn no_access_file(path: PathBuf) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(&path, "").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    path
}

fn visible_mount_id(path: &Path) -> u64 {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(path).unwrap();
    fd_mount_id(dir.as_raw_fd(), path).unwrap()
}

fn mountinfo_row(id: u64, mountpoint: &Path, access: &str) -> String {
    let escaped = mountpoint
        .to_str()
        .unwrap()
        .replace('\\', r"\134")
        .replace(' ', r"\040");
    format!("{id} 1 8:1 / {escaped} {access},nosuid - ext4 /dev/sda rw\n")
}

fn parse_table(text: &str) -> Result<Vec<MountInfoEntry>, String> {
    text.lines().map(parse_mountinfo_entry).collect()
}

/// One shared table must give every path the verdict, message included, that its own read would.
#[test]
fn shared_mount_table_keeps_every_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Every file here is on one real mount, so its ID stands for the topmost visible mount.
    let top = visible_mount_id(root);
    let below = top + 1;
    let file = |name: &str| no_access_file(root.join(name));

    let missing = root.join("missing");
    let link = root.join("link");
    std::os::unix::fs::symlink(file("link-target"), &link).unwrap();
    let readable = root.join("readable");
    std::fs::write(&readable, "x").unwrap();
    let socket = root.join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let uncovered = file("uncovered");
    let covered = file("covered");
    let writable = file("writable");
    let space = file("a space");
    let backslash = file(r"back\slash");
    let literal_escape = file(r"literal\040escape");
    let covered_again = file("covered-again");
    let parent_covered = file("parent-covered");
    let last_row_ro = file("last-row-ro");
    let last_row_rw = file("last-row-rw");

    let table = [
        mountinfo_row(top, root, "ro"),
        mountinfo_row(top, &covered, "ro"),
        mountinfo_row(top, &writable, "rw"),
        mountinfo_row(top, &space, "ro"),
        mountinfo_row(top, &backslash, "ro"),
        mountinfo_row(top, &literal_escape, "ro"),
        // a later writable mount on the same path hides the read-only one
        mountinfo_row(below, &covered_again, "ro"),
        mountinfo_row(top, &covered_again, "rw"),
        // a later mount on the parent hides the read-only one
        mountinfo_row(below, &parent_covered, "ro"),
        mountinfo_row(top, &last_row_ro, "rw"),
        mountinfo_row(top, &last_row_ro, "ro"),
        mountinfo_row(top, &last_row_rw, "ro"),
        mountinfo_row(top, &last_row_rw, "rw"),
    ]
    .concat();
    let read = || parse_table(&table);
    let shared = &mut MountTable::new(&read);

    let cases: [(&Path, Option<&str>); 14] = [
        (&missing, Some("no placeholder mount")),
        (&link, Some("is a symlink")),
        (&readable, Some("not a no-access placeholder")),
        (&socket, Some("live socket")),
        (&uncovered, Some("not the mountpoint")),
        (&covered, None),
        (&writable, Some("not read-only")),
        (&space, None),
        (&backslash, None),
        (&literal_escape, None),
        (&covered_again, Some("not read-only")),
        (&parent_covered, Some("not the mountpoint")),
        (&last_row_ro, None),
        (&last_row_rw, Some("not read-only")),
    ];
    for (path, expected) in cases {
        let verdict = verify_path_masked(path, shared);
        assert_eq!(verdict, verdict_reading_per_path(path, &read), "{path:?}");
        match (&verdict, expected) {
            (Ok(()), None) => {}
            (Err(err), Some(part)) if err.contains(part) => {}
            _ => panic!("{path:?}: got {verdict:?}, expected {expected:?}"),
        }
    }

    // A file that vanishes, or stops being a placeholder, after the table was read is still caught.
    std::fs::remove_file(&covered).unwrap();
    std::fs::remove_file(&space).unwrap();
    std::fs::write(&space, "x").unwrap();
    for path in [&covered, &space] {
        let verdict = verify_path_masked(path, shared);
        assert!(verdict.is_err(), "{path:?}");
        assert_eq!(verdict, verdict_reading_per_path(path, &read), "{path:?}");
    }
}

/// A mount table that cannot be read or parsed refuses every path; the failure is never kept as an empty or usable table.
#[test]
fn unreadable_mount_table_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let path = no_access_file(dir.path().join("denied"));
    let good = mountinfo_row(visible_mount_id(dir.path()), &path, "ro");
    let bad_escape = format!(r"{good}7 1 8:1 / /bad\09x ro - ext4 /dev/sda rw");
    let unreadable = || Err("could not open mountinfo".to_string());
    let unparsable = || parse_table(&bad_escape);
    let reads: [&dyn Fn() -> Result<Vec<MountInfoEntry>, String>; 2] = [&unreadable, &unparsable];
    for read in reads {
        let mounts = &mut MountTable::new(read);
        for _ in 0..2 {
            let verdict = verify_path_masked(&path, mounts);
            assert!(verdict.is_err());
            assert_eq!(verdict, verdict_reading_per_path(&path, read));
        }
    }
}

#[test]
fn one_pass_reads_the_mount_table_once_and_only_when_needed() {
    let dir = tempfile::tempdir().unwrap();
    let top = visible_mount_id(dir.path());
    let files: Vec<PathBuf> = (0..50)
        .map(|i| no_access_file(dir.path().join(format!("denied{i}"))))
        .collect();
    let table: String = files.iter().map(|f| mountinfo_row(top, f, "ro")).collect();
    let paths: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
    let reads = std::cell::Cell::new(0);
    let read = || {
        reads.set(reads.get() + 1);
        parse_table(&table)
    };

    let absent_socket = dir.path().join("absent.sock");
    verify_deny_paths(
        &[absent_socket.display().to_string()],
        &[absent_socket],
        &mut MountTable::new(&read),
    )
    .expect("an absent runtime socket needs no mount");
    assert_eq!(reads.get(), 0, "no path needed the mount table");

    // One placeholder goes through the runtime-socket arm, which shares the table.
    verify_deny_paths(&paths, &files[..1], &mut MountTable::new(&read))
        .expect("every path is covered");
    assert_eq!(
        reads.get(),
        1,
        "mount table reads for {} paths",
        paths.len()
    );
}

#[test]
fn a_mount_that_arrives_after_the_read_is_looked_up_afresh() {
    let path = Path::new("/denied");
    let table = std::cell::RefCell::new(mountinfo_row(1, path, "ro"));
    let read = || parse_table(&table.borrow());
    let mounts = &mut MountTable::new(&read);
    assert_eq!(mounts.rows(1).unwrap().len(), 1);

    table.borrow_mut().push_str(&mountinfo_row(2, path, "rw"));
    let err = verify_exact_read_only_mount_entry(path, 2, mounts.rows(2).unwrap())
        .expect_err("the later writable mount must be seen");
    assert!(err.contains("not read-only"), "unexpected error: {err}");
}
