//! F3 §9 T1-T10: the workspace tree snapshot store, on temp git repos.

use super::*;
use std::process::Command;
use tempfile::TempDir;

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

struct Fixture {
    _tmp: TempDir,
    repo: PathBuf,
    session: PathBuf,
    outside: PathBuf,
}

/// A repo with `files` committed, a session folder and an outside folder, all under one temp dir.
fn fixture(files: &[(&str, &[u8])]) -> Fixture {
    let tmp = TempDir::new().unwrap();
    let base = dunce::canonicalize(tmp.path()).unwrap();
    let repo = base.join("repo");
    let session = base.join("session");
    let outside = base.join("outside");
    for d in [&repo, &session, &outside] {
        std::fs::create_dir_all(d).unwrap();
    }
    git(&repo, &["init", "-q"]);
    for (p, bytes) in files {
        write(&repo.join(p), bytes);
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
    Fixture {
        _tmp: tmp,
        repo,
        session,
        outside,
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Start snapshot, `shell`, end snapshot: the window. It starts before its start pass, as the shell's does.
async fn window(store: &ShellSnapshotStore, shell: impl FnOnce()) -> ShellWindow {
    let at = Utc::now();
    let start = store.snapshot().await.unwrap();
    shell();
    let end = store.snapshot().await.unwrap();
    shell_window(&start, at, Some((&end, Utc::now())), store.scope())
}

/// The restore targets among `changes`: start state Present or Absent.
fn paths(changes: &[Change]) -> Vec<&str> {
    let mut v: Vec<&str> = changes
        .iter()
        .filter(|c| c.unknown.is_none())
        .map(|c| c.path.as_str())
        .collect();
    v.sort();
    v
}

/// The changes whose start state is Unknown.
fn unknown_paths(changes: &[Change]) -> Vec<&str> {
    let mut v: Vec<&str> = changes
        .iter()
        .filter(|c| c.unknown.is_some())
        .map(|c| c.path.as_str())
        .collect();
    v.sort();
    v
}

fn skip_of<'a>(w: &'a ShellWindow, path: &str) -> Option<SkipReason> {
    w.skipped.iter().find(|s| s.path == path).map(|s| s.reason)
}

fn tree_paths(f: &Fixture, tree: &str) -> Vec<String> {
    let out = Command::new("git")
        .args(["ls-tree", "-r", "--name-only", tree])
        .env(
            "GIT_OBJECT_DIRECTORY",
            f.session.join(STORE_DIR).join("objects"),
        )
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            f.repo.join(".git/objects"),
        )
        .current_dir(&f.repo)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Restore every Present or Absent target of `w`, as rewind does.
async fn restore_all(
    store: &ShellSnapshotStore,
    w: &ShellWindow,
) -> Vec<(String, Result<Option<FileIdentity>>)> {
    let changes = store.changed(w).await.unwrap();
    let ps: Vec<String> = paths(&changes).into_iter().map(str::to_owned).collect();
    store
        .restore(&w.start_tree, &ps, w.started_at)
        .await
        .unwrap()
}

fn all_ok<T: std::fmt::Debug>(results: &[(String, Result<T>)]) {
    for (p, r) in results {
        assert!(r.is_ok(), "{p}: {r:?}");
    }
}

#[test]
fn default_excludes_copy_matches_git_rs() {
    assert!(
        // A Windows checkout may have CRLF line ends.
        include_str!("git.rs")
            .replace("\r\n", "\n")
            .contains(DEFAULT_EXCLUDES_BLOCK),
        "shell_snapshot.rs DEFAULT_EXCLUDES_BLOCK drifted from git.rs"
    );
}

#[test]
fn t1_shell_created_file_is_added_and_restore_deletes_it() {
    rt().block_on(async {
        let f = fixture(&[("keep.txt", b"keep")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&f.repo.join("gen.txt"), b"generated")).await;
        let changes = store.changed(&w).await.unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "gen.txt");
        assert_eq!(changes[0].kind, ChangeKind::Added);
        all_ok(&restore_all(&store, &w).await);
        assert!(!f.repo.join("gen.txt").exists());
        assert_eq!(std::fs::read(f.repo.join("keep.txt")).unwrap(), b"keep");
    });
}

#[cfg(unix)]
#[test]
fn t2_binary_exec_bit_and_symlink_restore_byte_exact() {
    use std::os::unix::fs::PermissionsExt as _;
    rt().block_on(async {
        let mut bin = vec![0u8; 1 << 20];
        for (i, b) in bin.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let f = fixture(&[("bin.dat", &bin), ("run.sh", b"#!/bin/sh\necho hi\n")]);
        std::fs::set_permissions(
            f.repo.join("run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("bin.dat", f.repo.join("link")).unwrap();
        git(&f.repo, &["add", "-A"]);
        git(&f.repo, &["commit", "-q", "-m", "modes"]);

        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("bin.dat"), b"\0\0clobbered");
            write(&f.repo.join("run.sh"), b"#!/bin/sh\necho changed\n");
            std::fs::set_permissions(
                f.repo.join("run.sh"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            std::fs::remove_file(f.repo.join("link")).unwrap();
            std::os::unix::fs::symlink("elsewhere", f.repo.join("link")).unwrap();
        })
        .await;
        assert_eq!(
            paths(&store.changed(&w).await.unwrap()),
            ["bin.dat", "link", "run.sh"]
        );
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("bin.dat")).unwrap(), bin);
        assert_eq!(
            std::fs::read(f.repo.join("run.sh")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        let mode = std::fs::metadata(f.repo.join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "exec bit restored");
        assert_eq!(
            std::fs::read_link(f.repo.join("link")).unwrap(),
            Path::new("bin.dat")
        );
    });
}

#[test]
fn t3_ignored_file_is_neither_listed_nor_touched() {
    rt().block_on(async {
        let f = fixture(&[(".gitignore", b"*.log\n"), ("app.log", b"old")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("app.log"), b"new log");
            write(&f.repo.join("x.txt"), b"x");
        })
        .await;
        assert_eq!(paths(&store.changed(&w).await.unwrap()), ["x.txt"]);
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("app.log")).unwrap(), b"new log");
        assert!(!f.repo.join("x.txt").exists());
    });
}

#[test]
fn t4_large_untracked_file_is_skipped_and_not_stored() {
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let before = dir_size(&f.session.join(STORE_DIR));
        let w = window(&store, || {
            write(&f.repo.join("big.bin"), &vec![7u8; 17 << 20]);
        })
        .await;
        assert_eq!(skip_of(&w, "big.bin"), Some(SkipReason::TooLarge));
        assert!(store.changed(&w).await.unwrap().is_empty());
        let grown = dir_size(&f.session.join(STORE_DIR)) - before;
        assert!(grown < 1 << 20, "store grew {grown} bytes");
    });
}

#[test]
fn t5_secret_names_are_skipped_and_never_stored() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let secrets = [
            ".env",
            ".env.local",
            "node_modules/x.js",
            "id_rsa",
            "deep/cert.pem",
            // Any case, and the other common key, certificate and keystore names.
            "sub/.ENV",
            ".Env.Production",
            "Server.KEY",
            "Credentials.JSON",
            "id_ecdsa",
            "id_dsa",
            "cert.P12",
            "store.pfx",
            "app.jks",
            "release.keystore",
            "vault.kdbx",
            "putty.ppk",
            ".envrc",
            ".pgpass",
        ];
        let w = window(&store, || {
            for s in secrets {
                write(&f.repo.join(s), b"TOKEN=hunter2");
                #[cfg(unix)]
                std::fs::set_permissions(f.repo.join(s), std::fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
        })
        .await;
        for s in secrets {
            assert_eq!(skip_of(&w, s), Some(SkipReason::SecretName), "{s}");
        }
        let end = tree_paths(&f, w.end_tree.as_deref().unwrap());
        assert_eq!(end, ["a.txt"]);
        assert!(store.changed(&w).await.unwrap().is_empty());
    });
}

/// T5 second half: process-wide git env and index bits cannot hide a change.
#[test]
fn t5_literal_pathspecs_env_and_assume_unchanged_hide_nothing() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("tracked.txt", b"one")]);
        git(
            &f.repo,
            &["update-index", "--assume-unchanged", "tracked.txt"],
        );
        // SAFETY: this test runs in a process of its own.
        unsafe { std::env::set_var("GIT_LITERAL_PATHSPECS", "1") };
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("tracked.txt"), b"two");
            write(&f.repo.join("src/a.rs"), b"fn main() {}");
        })
        .await;
        assert_eq!(
            paths(&store.changed(&w).await.unwrap()),
            ["src/a.rs", "tracked.txt"]
        );
    });
}

fn user_git_state(repo: &Path) -> Vec<(String, Vec<u8>)> {
    let git_dir = repo.join(".git");
    let mut out = Vec::new();
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, base, out);
            } else {
                out.push((
                    p.strip_prefix(base).unwrap().display().to_string(),
                    std::fs::read(&p).unwrap(),
                ));
            }
        }
    }
    for name in ["index", "HEAD", "packed-refs", "config", "info/exclude"] {
        out.push((
            name.to_owned(),
            std::fs::read(git_dir.join(name)).unwrap_or_default(),
        ));
    }
    walk(&git_dir.join("refs"), &git_dir, &mut out);
    out.sort();
    out
}

#[test]
fn t6_user_git_files_are_byte_identical_after_snapshot_and_restore() {
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a"), ("dir/b.txt", b"b")]);
        git(&f.repo, &["pack-refs", "--all"]);
        let before = user_git_state(&f.repo);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("a.txt"), b"changed");
            std::fs::remove_file(f.repo.join("dir/b.txt")).unwrap();
            write(&f.repo.join("new.txt"), b"new");
        })
        .await;
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(f.repo.join("dir/b.txt")).unwrap(), b"b");
        assert_eq!(user_git_state(&f.repo), before);
    });
}

#[test]
fn t7_non_git_folder_is_not_git() {
    rt().block_on(async {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let err = ShellSnapshotStore::open(&tmp.path().join("s"), &plain)
            .await
            .unwrap_err();
        assert_eq!(err, DisabledReason::NotGit);
    });
}

#[test]
fn t7_untrusted_folder_spawns_no_git() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a")]);
        static REFUSED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        REFUSED.set(f.repo.clone()).unwrap();
        fuigo_tty_utils::install_repo_exec_judge(|dir| !dir.starts_with(REFUSED.get().unwrap()));
        let spawns = GIT_SPAWNS.load(std::sync::atomic::Ordering::SeqCst);
        let err = ShellSnapshotStore::open(&f.session, &f.repo.join("."))
            .await
            .unwrap_err();
        assert_eq!(err, DisabledReason::Untrusted);
        assert_eq!(GIT_SPAWNS.load(std::sync::atomic::Ordering::SeqCst), spawns);
    });
}

/// The judgment is made on the repo root git runs in: a trusted cwd inside an untrusted root is still refused, after
/// the one `rev-parse` that finds the root (run in the trusted cwd).
#[test]
fn t7_untrusted_repo_root_refuses_a_trusted_cwd() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("pkg/a.txt", b"a")]);
        static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        ROOT.set(f.repo.clone()).unwrap();
        fuigo_tty_utils::install_repo_exec_judge(|dir| dir != ROOT.get().unwrap().as_path());
        let spawns = GIT_SPAWNS.load(std::sync::atomic::Ordering::SeqCst);
        let err = ShellSnapshotStore::open(&f.session, &f.repo.join("pkg"))
            .await
            .unwrap_err();
        assert_eq!(err, DisabledReason::Untrusted);
        assert_eq!(
            GIT_SPAWNS.load(std::sync::atomic::Ordering::SeqCst),
            spawns + 1
        );
    });
}

#[test]
fn t8_subdirectory_scope_uses_session_paths() {
    rt().block_on(async {
        let f = fixture(&[
            ("pkg/lib.rs", b"lib"),
            ("pkg/pkg/new", b"decoy"),
            ("top.txt", b"t"),
        ]);
        let cwd = f.repo.join("pkg");
        let store = ShellSnapshotStore::open(&f.session, &cwd).await.unwrap();
        assert_eq!(store.scope(), "pkg");
        let w = window(&store, || {
            write(&f.repo.join("top.txt"), b"outside the scope");
            write(&cwd.join("new"), b"made by the shell");
        })
        .await;
        let changes = store.changed(&w).await.unwrap();
        assert_eq!(paths(&changes), ["new"]);
        all_ok(&restore_all(&store, &w).await);
        assert!(!cwd.join("new").exists());
        assert_eq!(std::fs::read(cwd.join("pkg/new")).unwrap(), b"decoy");
        assert_eq!(
            std::fs::read(f.repo.join("top.txt")).unwrap(),
            b"outside the scope"
        );
    });
}

#[test]
fn t9_filter_paths_are_skipped_and_their_filter_never_runs() {
    rt().block_on(async {
        let f = fixture(&[(".gitattributes", b"*.crypt filter=marker\n")]);
        let marker = f.outside.join("MARKER");
        git(
            &f.repo,
            &[
                "config",
                "filter.marker.clean",
                &format!("sh -c 'touch {}; cat'", marker.display()),
            ],
        );
        git(
            &f.repo,
            &[
                "config",
                "filter.marker.smudge",
                &format!("sh -c 'touch {}; cat'", marker.display()),
            ],
        );
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&f.repo.join("s.crypt"), b"plaintext")).await;
        assert_eq!(skip_of(&w, "s.crypt"), Some(SkipReason::Filtered));
        assert!(store.changed(&w).await.unwrap().is_empty());
        assert!(!marker.exists(), "the filter program ran");
    });
}

#[test]
fn t9_eol_and_ident_bytes_restore_exactly_and_eol_only_edits_count() {
    rt().block_on(async {
        let mixed: &[u8] = b"one\r\ntwo\nthree\r\n";
        let ident: &[u8] = b"id: $Id$\r\nbody\n";
        let f = fixture(&[
            (".gitattributes", b"* text=auto\nident.txt ident\n"),
            ("mixed.txt", mixed),
            ("ident.txt", ident),
            ("lf.txt", b"a\nb\n"),
        ]);
        git(&f.repo, &["config", "core.autocrlf", "true"]);
        // The working copy keeps these raw bytes; git's normalized index form is never consulted.
        write(&f.repo.join("mixed.txt"), mixed);
        write(&f.repo.join("ident.txt"), ident);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("mixed.txt"), b"rewritten\n");
            write(&f.repo.join("ident.txt"), b"id: $Id: abc $\nbody\n");
            write(&f.repo.join("lf.txt"), b"a\r\nb\r\n");
        })
        .await;
        assert_eq!(
            paths(&store.changed(&w).await.unwrap()),
            ["ident.txt", "lf.txt", "mixed.txt"]
        );
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("mixed.txt")).unwrap(), mixed);
        assert_eq!(std::fs::read(f.repo.join("ident.txt")).unwrap(), ident);
        assert_eq!(std::fs::read(f.repo.join("lf.txt")).unwrap(), b"a\nb\n");
    });
}

// Windows does not allow these characters in file names.
#[cfg(not(windows))]
#[test]
fn quoted_names_hash_and_restore() {
    rt().block_on(async {
        let f = fixture(&[("plain.txt", b"p")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let names = ["a\nb", "cr\r", "\"q", "t\tb"];
        let w = window(&store, || {
            for n in names {
                write(&f.repo.join(n), n.as_bytes());
            }
        })
        .await;
        let mut want = names.to_vec();
        want.sort();
        assert_eq!(paths(&store.changed(&w).await.unwrap()), want);
        let now = store.hash_current(&names.map(str::to_owned)).await.unwrap();
        assert!(now.iter().all(|s| matches!(s, PathState::Present(..))));
        all_ok(&restore_all(&store, &w).await);
        for n in names {
            assert!(!f.repo.join(n).exists(), "{n:?}");
        }
    });
}

#[test]
fn hash_current_matches_the_window_end() {
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&f.repo.join("a.txt"), b"a\r\n")).await;
        let change = &store.changed(&w).await.unwrap()[0];
        let now = store
            .hash_current(&["a.txt".to_owned(), "gone.txt".to_owned()])
            .await
            .unwrap();
        assert_eq!(
            Some(&now[0]),
            change
                .after
                .as_ref()
                .map(|(mode, id)| PathState::Present(*mode, id.clone()))
                .as_ref()
        );
        assert_eq!(now[1], PathState::Absent);
    });
}

#[cfg(unix)]
#[test]
fn t10_restore_never_writes_through_a_linked_folder() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("d/x", b"inside"), ("keep", b"k")]);
        write(&f.outside.join("x"), b"outside x");
        let outside_before = || {
            let mut v: Vec<_> = std::fs::read_dir(&f.outside)
                .unwrap()
                .flatten()
                .map(|e| (e.file_name(), std::fs::read(e.path()).unwrap_or_default()))
                .collect();
            v.sort();
            v
        };
        let snapshot_outside = outside_before();
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();

        // The shell swaps folder `d` for a link to an outside folder. Only the end pass meets the link on the way to
        // d/x: its start state was read, so restore deletes the link, then recreates d/x.
        let w = window(&store, || {
            std::fs::remove_dir_all(f.repo.join("d")).unwrap();
            std::os::unix::fs::symlink(&f.outside, f.repo.join("d")).unwrap();
        })
        .await;
        assert!(
            w.skipped.iter().any(|s| s.path == "d/x" && s.end_only),
            "{:?}",
            w.skipped
        );
        let changes = store.changed(&w).await.unwrap();
        assert_eq!(paths(&changes), ["d", "d/x"]);
        all_ok(&restore_all(&store, &w).await);
        assert!(f.repo.join("d").symlink_metadata().unwrap().is_dir());
        assert_eq!(std::fs::read(f.repo.join("d/x")).unwrap(), b"inside");
        assert_eq!(outside_before(), snapshot_outside);

        // A link left in place (not in any window): a write and a delete below it both fail.
        std::fs::remove_dir_all(f.repo.join("d")).unwrap();
        std::os::unix::fs::symlink(&f.outside, f.repo.join("d")).unwrap();
        write(&f.outside.join("new"), b"outside new");
        let snapshot_outside = outside_before();
        let r = store
            .restore(
                &w.start_tree,
                &["d/x".to_owned(), "d/new".to_owned()],
                w.started_at,
            )
            .await
            .unwrap();
        for (p, res) in &r {
            let err = format!("{:#}", res.as_ref().unwrap_err());
            assert!(err.contains("a folder in its path is a link"), "{p}: {err}");
        }
        assert_eq!(outside_before(), snapshot_outside);
        std::fs::remove_file(f.repo.join("d")).unwrap();
        write(&f.repo.join("d/x"), b"inside");

        // A 17 MiB file skipped at start and shrunk by the shell is unknown, never a delete target.
        write(&f.repo.join("huge.bin"), &vec![1u8; 17 << 20]);
        let w2 = window(&store, || write(&f.repo.join("huge.bin"), &[2u8; 1024])).await;
        assert_eq!(skip_of(&w2, "huge.bin"), Some(SkipReason::TooLarge));
        assert!(paths(&store.changed(&w2).await.unwrap()).is_empty());

        // `d` is swapped for an outside link after restore holds d's handle: the write and the delete stay inside.
        write(&f.repo.join("d/new"), b"made by the shell");
        let (repo, outside) = (f.repo.clone(), f.outside.clone());
        *confined::AFTER_PARENT_OPEN.lock().unwrap() = Some(Box::new(move || {
            if repo.join("d").symlink_metadata().is_ok_and(|m| m.is_dir()) {
                std::fs::rename(repo.join("d"), repo.join("d.moved")).unwrap();
                std::os::unix::fs::symlink(&outside, repo.join("d")).unwrap();
            }
        }));
        let snapshot_outside = outside_before();
        let r = store
            .restore(&w.start_tree, &["d/new".to_owned()], w.started_at)
            .await
            .unwrap();
        all_ok(&r);
        assert!(
            !f.repo.join("d.moved/new").exists(),
            "deleted through the held handle"
        );
        std::fs::remove_file(f.repo.join("d")).unwrap();
        std::fs::rename(f.repo.join("d.moved"), f.repo.join("d")).unwrap();
        write(&f.repo.join("d/x"), b"changed");
        let r = store
            .restore(&w.start_tree, &["d/x".to_owned()], w.started_at)
            .await
            .unwrap();
        all_ok(&r);
        *confined::AFTER_PARENT_OPEN.lock().unwrap() = None;
        assert_eq!(std::fs::read(f.repo.join("d.moved/x")).unwrap(), b"inside");
        assert_eq!(outside_before(), snapshot_outside);
    });
}

#[test]
fn removed_and_retyped_paths_track_across_passes() {
    rt().block_on(async {
        let f = fixture(&[("a", b"file"), ("b.txt", b"b")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        // A file becomes a folder of the same name, and another file goes away.
        let w = window(&store, || {
            std::fs::remove_file(f.repo.join("a")).unwrap();
            write(&f.repo.join("a/inner"), b"inner");
            std::fs::remove_file(f.repo.join("b.txt")).unwrap();
        })
        .await;
        let changes = store.changed(&w).await.unwrap();
        assert_eq!(paths(&changes), ["a", "b.txt"]);
        // The walk to a/inner at the start meets file `a` (a non-folder component), so its start is unknown.
        assert_eq!(unknown_paths(&changes), ["a/inner"]);
        // A third pass with no change is clean.
        let start = store.snapshot().await.unwrap();
        assert_eq!(start.tree, w.end_tree.clone().unwrap());
        // Restore leaves a/inner, so file `a` cannot come back over its folder; b.txt does.
        let r = restore_all(&store, &w).await;
        let failed: Vec<&str> = r
            .iter()
            .filter(|(_, res)| res.is_err())
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(failed, ["a"], "{r:?}");
        assert_eq!(std::fs::read(f.repo.join("a/inner")).unwrap(), b"inner");
        assert_eq!(std::fs::read(f.repo.join("b.txt")).unwrap(), b"b");
        std::fs::remove_dir_all(f.repo.join("a")).unwrap();
        write(&f.repo.join("a"), b"file");
        // A folder that still holds a file the window never saw is not removed: that file fails instead.
        let w = window(&store, || {
            std::fs::remove_file(f.repo.join("a")).unwrap();
            write(&f.repo.join("a/inner"), b"inner");
        })
        .await;
        write(&f.repo.join("a/user.txt"), b"the user's");
        let r = store
            .restore(
                &w.start_tree,
                &["a/inner".to_owned(), "a".to_owned()],
                w.started_at,
            )
            .await
            .unwrap();
        assert!(r[0].1.is_ok() && r[1].1.is_err(), "{r:?}");
        assert_eq!(
            std::fs::read(f.repo.join("a/user.txt")).unwrap(),
            b"the user's"
        );
    });
}

/// The byte cap counts objects newly written: a first pass over committed files writes nothing and skips nothing; a
/// warm pass over 135 MiB of new bytes skips what is past 128 MiB, and the next pass picks it up.
#[test]
fn byte_cap_counts_only_newly_written_objects() {
    rt().block_on(async {
        let chunk = 15usize << 20;
        let names: Vec<String> = (0..9).map(|i| format!("blob{i}.bin")).collect();
        let files: Vec<(&str, Vec<u8>)> = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.as_str(), vec![i as u8; chunk]))
            .collect();
        let refs: Vec<(&str, &[u8])> = files.iter().map(|(n, b)| (*n, b.as_slice())).collect();
        let f = fixture(&refs);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let first = store.snapshot().await.unwrap();
        assert!(first.skipped.is_empty(), "{:?}", first.skipped);
        assert!(dir_size(&f.session.join(STORE_DIR).join("objects")) < 1 << 20);

        let at = Utc::now();
        for (i, n) in names.iter().enumerate() {
            write(&f.repo.join(n), &vec![100 + i as u8; chunk]);
        }
        let end = store.snapshot().await.unwrap();
        let capped: Vec<&str> = end
            .skipped
            .iter()
            .filter(|s| s.reason == SkipReason::OverByteCap)
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(capped.len(), 1, "{:?}", end.skipped);
        let w = shell_window(&first, at, Some((&end, Utc::now())), store.scope());
        let changed = store.changed(&w).await.unwrap();
        // Capped by the end pass only: its start state was read, so it is a restore target like the other eight.
        assert_eq!(paths(&changed).len(), 9);
        assert!(unknown_paths(&changed).is_empty(), "{changed:?}");

        let next = store.snapshot().await.unwrap();
        assert!(next.skipped.is_empty(), "{:?}", next.skipped);
        assert!(tree_paths(&f, &next.tree).iter().any(|p| p == capped[0]));
    });
}

/// A file cannot be put back over a folder that restore holds open: Windows refuses to rename a held ancestor.
#[cfg(windows)]
#[test]
fn t10_windows_held_ancestor_cannot_be_renamed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("d/x", b"inside")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&f.repo.join("d/x"), b"changed")).await;
        let (repo, renamed) = (
            f.repo.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(None)),
        );
        let seen = renamed.clone();
        *confined::AFTER_PARENT_OPEN.lock().unwrap() = Some(Box::new(move || {
            *seen.lock().unwrap() =
                Some(std::fs::rename(repo.join("d"), repo.join("d.moved")).is_ok());
        }));
        all_ok(&restore_all(&store, &w).await);
        *confined::AFTER_PARENT_OPEN.lock().unwrap() = None;
        assert_eq!(
            *renamed.lock().unwrap(),
            Some(false),
            "a held ancestor was renamed"
        );
        assert_eq!(std::fs::read(f.repo.join("d/x")).unwrap(), b"inside");
    });
}

/// A command that made a file and a directory link: rewind removes the link itself (Windows refuses to delete a
/// directory link as a file) and both, and leaves the linked folder and its files alone.
#[cfg(windows)]
#[test]
fn a_directory_link_a_command_made_is_removed_not_followed() {
    rt().block_on(async {
        let f = fixture(&[("d/inner.txt", b"inner")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let mut linked = Ok(());
        let w = window(&store, || {
            write(&f.repo.join("a.txt"), b"made");
            linked = std::os::windows::fs::symlink_dir("d", f.repo.join("lnk"));
        })
        .await;
        // Error 1314: this account lacks the symlink privilege. CI runs as an administrator, so fail, never skip.
        linked.expect("create a directory link (error 1314 = no symlink privilege)");
        all_ok(&restore_all(&store, &w).await);
        assert!(f.repo.join("lnk").symlink_metadata().is_err());
        assert!(!f.repo.join("a.txt").exists());
        assert_eq!(std::fs::read(f.repo.join("d/inner.txt")).unwrap(), b"inner");
    });
}

// Rewind deletes a path only when the start snapshot positively recorded it absent.

/// A nested repo that loses `.git` in the turn; its files existed before and are never deleted.
#[test]
fn r11_nested_repo_that_loses_git_is_never_deleted() {
    rt().block_on(async {
        let f = fixture(&[("keep", b"k")]);
        let lib = f.repo.join("vendor/lib");
        write(&lib.join("a.c"), b"int main;");
        git(&lib, &["init", "-q"]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            std::fs::remove_dir_all(lib.join(".git")).unwrap()
        })
        .await;
        let changes = store.changed(&w).await.unwrap();
        assert!(!paths(&changes).contains(&"vendor/lib/a.c"), "{changes:?}");
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(lib.join("a.c")).unwrap(), b"int main;");
    });
}

/// Fable H3 / Astra H4: an ignore rule removed mid-turn; files it hid (one also edited by the turn) are never deleted.
#[test]
fn r11_ignore_rule_removed_mid_turn_never_deletes_what_it_hid() {
    rt().block_on(async {
        let f = fixture(&[(".gitignore", b"data/\n*.db\n")]);
        write(&f.repo.join("data/x.db"), b"user db");
        write(&f.repo.join("top.db"), b"user top");
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join(".gitignore"), b"");
            write(&f.repo.join("data/x.db"), b"edited by the turn");
        })
        .await;
        assert_eq!(paths(&store.changed(&w).await.unwrap()), [".gitignore"]);
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(
            std::fs::read(f.repo.join("data/x.db")).unwrap(),
            b"edited by the turn"
        );
        assert_eq!(std::fs::read(f.repo.join("top.db")).unwrap(), b"user top");
        assert_eq!(
            std::fs::read(f.repo.join(".gitignore")).unwrap(),
            b"data/\n*.db\n"
        );
    });
}

/// A folder unreadable at the start (tracked and untracked files inside) that the turn makes readable.
/// Root reads through mode 000, so this proves nothing as root: the lane runs it as an unprivileged user.
#[cfg(unix)]
#[test]
fn r11_unreadable_folder_that_becomes_readable_is_never_deleted() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped as root: mode 000 blocks nothing");
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("d/x", b"tracked"), ("keep", b"k")]);
        write(&f.repo.join("d/y"), b"untracked");
        let mode =
            |m| std::fs::set_permissions(f.repo.join("d"), std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || mode(0o755).unwrap()).await;
        let changes = store.changed(&w).await.unwrap();
        assert!(paths(&changes).is_empty(), "{changes:?}");
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("d/x")).unwrap(), b"tracked");
        assert_eq!(std::fs::read(f.repo.join("d/y")).unwrap(), b"untracked");
    });
}

/// Files at restore's temp names that restore did not create are never touched.
#[test]
fn r11_restore_temp_name_collision_leaves_the_other_file() {
    rt().block_on(async {
        let f = fixture(&[("x", b"one")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&f.repo.join("x"), b"two!")).await;
        let pid = std::process::id();
        let old = f.repo.join(format!(".x.fuigo-rewind-{pid}.tmp"));
        let first = f.repo.join(format!(".fuigo-rewind-{pid}-0.tmp"));
        write(&old, b"the user's");
        write(&first, b"also the user's");
        all_ok(
            &store
                .restore(&w.start_tree, &["x".to_owned()], w.started_at)
                .await
                .unwrap(),
        );
        assert_eq!(std::fs::read(f.repo.join("x")).unwrap(), b"one");
        assert_eq!(std::fs::read(&old).unwrap(), b"the user's");
        assert_eq!(std::fs::read(&first).unwrap(), b"also the user's");
    });
}

/// With cwd `repo/a/b`, folder `a` swapped for a link to an outside folder holding `b/` before restore.
#[cfg(unix)]
#[test]
fn r11_scope_folder_swapped_for_a_link_before_restore_writes_nothing_outside() {
    rt().block_on(async {
        let f = fixture(&[("a/b/x", b"inside")]);
        let cwd = f.repo.join("a/b");
        let store = ShellSnapshotStore::open(&f.session, &cwd).await.unwrap();
        let w = window(&store, || write(&cwd.join("x"), b"changed")).await;
        std::fs::rename(f.repo.join("a"), f.repo.join("a.moved")).unwrap();
        std::fs::create_dir_all(f.outside.join("b")).unwrap();
        std::os::unix::fs::symlink(&f.outside, f.repo.join("a")).unwrap();
        let r = store
            .restore(&w.start_tree, &["x".to_owned()], w.started_at)
            .await
            .unwrap();
        assert!(!f.outside.join("b/x").exists(), "restore wrote outside");
        let err = format!("{:#}", r[0].1.as_ref().unwrap_err());
        assert!(err.contains("a folder in its path is a link"), "{err}");
    });
}

/// A file swapped for a link to an outside secret between its lstat and its hash is unknown, and the
/// secret's bytes are not kept in the store.
#[cfg(unix)]
#[test]
fn r11_file_swapped_for_a_link_between_lstat_and_hash_is_unknown() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("f.txt", b"one")]);
        let secret = f.outside.join("secret");
        write(&secret, b"OUTSIDE SECRET");
        let secret_id = git(&f.repo, &["hash-object", secret.to_str().unwrap()]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        store.snapshot().await.unwrap();
        write(&f.repo.join("f.txt"), b"two, longer");
        let (file, target) = (f.repo.join("f.txt"), secret.clone());
        *BEFORE_HASH.lock().unwrap() = Some(Box::new(move || {
            if file.symlink_metadata().is_ok_and(|m| m.is_file()) {
                std::fs::remove_file(&file).unwrap();
                std::os::unix::fs::symlink(&target, &file).unwrap();
            }
        }));
        let end = store.snapshot().await.unwrap();
        *BEFORE_HASH.lock().unwrap() = None;
        let loose = f
            .session
            .join(STORE_DIR)
            .join("objects")
            .join(&secret_id[..2])
            .join(&secret_id[2..]);
        assert!(!loose.exists(), "the outside secret was stored");
        assert!(
            end.skipped.iter().any(|s| s.path == "f.txt"),
            "{:?}",
            end.skipped
        );
    });
}

/// A file that goes away while a pass hashes (an editor's or a build's temporary file) is unknown on its own: the pass
/// still saves the others.
#[test]
fn a_file_gone_while_a_pass_hashes_does_not_fail_the_pass() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    for hook in [&BEFORE_HASH, &BEFORE_WRITE] {
        rt().block_on(async {
            let f = fixture(&[("a.txt", b"one")]);
            let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
            let started_at = Utc::now();
            let start = store.snapshot().await.unwrap();
            write(&f.repo.join("a.txt"), b"two, longer");
            let gone = f.repo.join(".a.txt.tmp");
            write(&gone, b"short-lived");
            *hook.lock().unwrap() = Some(Box::new(move || {
                let _ = std::fs::remove_file(&gone);
            }));
            let end = store.snapshot().await;
            *hook.lock().unwrap() = None;
            let end = end.expect("the pass finishes");
            let skipped: Vec<&str> = end.skipped.iter().map(|s| s.path.as_str()).collect();
            assert_eq!(skipped, [".a.txt.tmp"]);
            let w = shell_window(&start, started_at, Some((&end, Utc::now())), store.scope());
            let changes = store.changed(&w).await.unwrap();
            let changed: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
            assert_eq!(changed, ["a.txt"]);
        });
    }
}

/// A window keeps only skips that changed between its two passes, so unchanged skips cost nothing.
#[test]
fn r11_skip_list_stays_bounded_across_windows() {
    rt().block_on(async {
        let f = fixture(&[("a.txt", b"a")]);
        for i in 0..300 {
            write(&f.repo.join(format!("node_modules/p{i}.js")), b"module");
        }
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        for round in 0..3u8 {
            let w = window(&store, || write(&f.repo.join("a.txt"), &[b'a', round])).await;
            assert!(w.skipped.is_empty(), "{} skips kept", w.skipped.len());
        }
        let w = window(&store, || {
            write(&f.repo.join("node_modules/p7.js"), b"edited module")
        })
        .await;
        let kept: Vec<&str> = w.skipped.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(kept, ["node_modules/p7.js"]);
    });
}

// One tri-state everywhere. Rewind writes or deletes only Present and Absent targets; Unknown stays as it is.

/// A path as a walk that never follows a link sees it.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    File(Vec<u8>),
    Link(PathBuf),
    Special,
}

/// Every file, link and special file under `roots` (`.git` folders left out), never following a link.
#[cfg(unix)]
fn disk(roots: &[&Path]) -> BTreeMap<PathBuf, Node> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Node>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = p.symlink_metadata() else {
                continue;
            };
            let ft = m.file_type();
            if ft.is_symlink() {
                out.insert(p.clone(), Node::Link(std::fs::read_link(&p).unwrap()));
            } else if ft.is_dir() {
                if e.file_name() != ".git" {
                    walk(&p, out);
                }
            } else if ft.is_file() {
                out.insert(p.clone(), Node::File(std::fs::read(&p).unwrap()));
            } else {
                out.insert(p.clone(), Node::Special);
            }
        }
    }
    let mut out = BTreeMap::new();
    for r in roots {
        walk(r, &mut out);
    }
    out
}

/// A small deterministic generator (xorshift), so every seed is the same tree and turn on every run.
#[cfg(unix)]
struct Gen(u64);

#[cfg(unix)]
impl Gen {
    fn new(seed: u64) -> Gen {
        Gen(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn coin(&mut self) -> bool {
        self.next().is_multiple_of(2)
    }
}

fn set_exclude(repo: &Path, lines: &[&str]) {
    write(&repo.join(".git/info/exclude"), lines.join("\n").as_bytes());
}

/// One seed: a tree with tracked, untracked and ignored files, a nested repo, a gitlink (with or without its `.git`),
/// links in and out, a tracked path below a link to an ignored folder, and a tracked path that is now a fifo; a session
/// at the repo root, in a folder, or inside an ignored folder; a turn that changes only git metadata or swaps links
/// (it writes no file bytes). Rewind must change nothing but paths the turn changed, each back to its state before the
/// turn, and must lose no file's bytes.
#[cfg(unix)]
async fn r23_case(seed: u64) -> std::result::Result<(), String> {
    let mut g = Gen::new(seed);
    let f = fixture(&[
        ("t/a.txt", b"tracked a"),
        ("t/deep/b.txt", b"tracked b"),
        ("top.txt", b"tracked top"),
        ("pipe", b"tracked pipe"),
        ("ld/x", b"tracked x below ld"),
    ]);
    let r = &f.repo;
    write(&r.join("u/new.txt"), b"untracked new");
    write(&r.join("t/u.txt"), b"untracked in t");
    set_exclude(r, &["*.log", "ign/", "cache/", "ldr/"]);
    write(&r.join("x.log"), b"ignored log");
    write(&r.join("t/y.log"), b"ignored log in t");
    write(&r.join("ign/a"), b"ignored a");
    write(&r.join("ign/play/p.txt"), b"ignored p");
    write(&r.join("ign/play/sub/q.txt"), b"ignored q");
    write(&r.join("cache/c"), b"ignored cache c");
    write(&r.join("nr/a.c"), b"nested repo file");
    git(&r.join("nr"), &["init", "-q"]);
    write(&r.join("gl/a.c"), b"gitlink folder file");
    let head = git(r, &["rev-parse", "HEAD"]);
    git(
        r,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},gl"),
        ],
    );
    let gl_has_git = g.coin();
    if gl_has_git {
        git(&r.join("gl"), &["init", "-q"]);
    }
    write(&f.outside.join("o.txt"), b"outside o");
    write(&f.outside.join("other/o2.txt"), b"outside o2");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&f.outside, r.join("lo")).unwrap();
        std::os::unix::fs::symlink("top.txt", r.join("lf")).unwrap();
        // The index tracks ld/x, but ld is now a link to an ignored folder that holds the only copy of its bytes.
        write(&r.join("ldr/x"), b"only copy, ignored ldr/x");
        std::fs::remove_dir_all(r.join("ld")).unwrap();
        std::os::unix::fs::symlink("ldr", r.join("ld")).unwrap();
        // A tracked path that is now a fifo.
        std::fs::remove_file(r.join("pipe")).unwrap();
        let c = std::ffi::CString::new(r.join("pipe").to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    }
    let scope = ["", "t", "ign", "ign/play"][(g.next() % 4) as usize];
    let cwd = if scope.is_empty() {
        r.clone()
    } else {
        r.join(scope)
    };
    let store = ShellSnapshotStore::open(&f.session, &cwd)
        .await
        .map_err(|e| format!("open: {e:?}"))?;

    let pre = disk(&[r, &f.outside]);
    let at = Utc::now();
    let start = store.snapshot().await.map_err(|e| e.to_string())?;
    // The turn: git metadata and link swaps only.
    let mut ops = Vec::new();
    while ops.is_empty() {
        for op in 0..9u8 {
            if g.coin() {
                ops.push(op);
            }
        }
    }
    for op in &ops {
        match op {
            0 => set_exclude(r, &[]),
            1 => set_exclude(r, &["*.log", "cache/", "ldr/"]),
            2 => {
                git(r, &["add", "-f", "ign/a"]);
            }
            3 => {
                git(r, &["update-index", "--force-remove", "top.txt"]);
            }
            4 => std::fs::remove_dir_all(r.join("nr/.git")).unwrap(),
            5 => {
                git(r, &["update-index", "--force-remove", "gl"]);
                let _ = std::fs::remove_dir_all(r.join("gl/.git"));
            }
            #[cfg(unix)]
            6 => {
                // Swap the link for the ignored folder it pointed to.
                std::fs::remove_file(r.join("ld")).unwrap();
                std::fs::rename(r.join("ldr"), r.join("ld")).unwrap();
            }
            #[cfg(unix)]
            7 => {
                std::fs::remove_file(r.join("lo")).unwrap();
                std::os::unix::fs::symlink(f.outside.join("other"), r.join("lo")).unwrap();
            }
            #[cfg(unix)]
            8 => {
                // The fifo goes; an ignored file is moved onto the tracked path.
                std::fs::remove_file(r.join("pipe")).unwrap();
                std::fs::rename(r.join("cache/c"), r.join("pipe")).unwrap();
            }
            _ => {}
        }
    }
    let mid = disk(&[r, &f.outside]);
    let end = store.snapshot().await.map_err(|e| e.to_string())?;
    let w = shell_window(&start, at, Some((&end, Utc::now())), store.scope());
    let changes = store.changed(&w).await.map_err(|e| e.to_string())?;
    let targets: Vec<String> = paths(&changes).into_iter().map(str::to_owned).collect();
    store
        .restore(&w.start_tree, &targets, w.started_at)
        .await
        .map_err(|e| e.to_string())?;
    let post = disk(&[r, &f.outside]);

    let why = |what: String| {
        format!("seed {seed}, scope {scope:?}, ops {ops:?}, gitlink .git {gl_has_git}: {what}")
    };
    for p in mid.keys().chain(post.keys()) {
        if post.get(p) != mid.get(p) && post.get(p) != pre.get(p) {
            return Err(why(format!(
                "rewind changed {} to {:?}; before the turn it was {:?}",
                p.display(),
                post.get(p),
                pre.get(p)
            )));
        }
    }
    let kept: HashSet<&Vec<u8>> = post
        .values()
        .filter_map(|n| match n {
            Node::File(b) => Some(b),
            _ => None,
        })
        .collect();
    for (p, n) in &pre {
        if let Node::File(b) = n
            && !kept.contains(b)
        {
            return Err(why(format!("the bytes of {} are gone", p.display())));
        }
    }
    Ok(())
}

#[cfg(unix)]
const R23_SEEDS: u64 = 24;

/// R-23 acceptance: the invariant holds on every seed with the ctime guard off, so the tri-state alone carries it.
#[cfg(unix)]
#[test]
fn r23_rewind_changes_only_what_the_turn_changed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        knob::OFF.store(knob::CTIME_GUARD, std::sync::atomic::Ordering::SeqCst);
        let failures: Vec<String> = {
            let mut v = Vec::new();
            for seed in 0..R23_SEEDS {
                if let Err(e) = r23_case(seed).await {
                    v.push(e);
                }
            }
            v
        };
        knob::OFF.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(failures.is_empty(), "{failures:#?}");
    });
}

/// R-23 acceptance: with any one Unknown case removed (and the ctime guard off), some seed breaks the invariant.
#[cfg(unix)]
#[test]
fn r23_each_unknown_case_is_load_bearing() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let mut missed = Vec::new();
        for (name, bit) in knob::ALL {
            if bit == knob::CTIME_GUARD {
                continue;
            }
            knob::OFF.store(bit | knob::CTIME_GUARD, std::sync::atomic::Ordering::SeqCst);
            let mut caught = false;
            for seed in 0..R23_SEEDS {
                if let Err(e) = r23_case(seed).await {
                    eprintln!("without {name}: {e}");
                    caught = true;
                    break;
                }
            }
            if !caught {
                missed.push(name);
            }
        }
        knob::OFF.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(missed.is_empty(), "not caught when removed: {missed:?}");
    });
}

/// A session inside an ignored folder; the turn un-ignores it, or force-adds one file. Nothing it hid is
/// deleted.
#[test]
fn r23_session_inside_an_ignored_folder_never_deletes() {
    rt().block_on(async {
        for force_add in [false, true] {
            let f = fixture(&[("keep", b"k")]);
            set_exclude(&f.repo, &["play/"]);
            write(&f.repo.join("play/p.txt"), b"p");
            write(&f.repo.join("play/sub/q.txt"), b"q");
            let store = ShellSnapshotStore::open(&f.session, &f.repo.join("play"))
                .await
                .unwrap();
            let w = window(&store, || {
                if force_add {
                    git(&f.repo, &["add", "-f", "play/sub/q.txt"]);
                } else {
                    set_exclude(&f.repo, &[]);
                }
            })
            .await;
            let changes = store.changed(&w).await.unwrap();
            assert!(paths(&changes).is_empty(), "{changes:?}");
            all_ok(&restore_all(&store, &w).await);
            assert_eq!(std::fs::read(f.repo.join("play/p.txt")).unwrap(), b"p");
            assert_eq!(std::fs::read(f.repo.join("play/sub/q.txt")).unwrap(), b"q");
        }
    });
}

/// A gitlink whose folder has no `.git`; the turn drops the gitlink. Its files are never deleted.
#[test]
fn r23_gitlink_folder_without_git_is_never_deleted() {
    rt().block_on(async {
        let f = fixture(&[("keep", b"k")]);
        write(&f.repo.join("sub/a.c"), b"int a;");
        let head = git(&f.repo, &["rev-parse", "HEAD"]);
        git(
            &f.repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        );
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            git(&f.repo, &["update-index", "--force-remove", "sub"]);
        })
        .await;
        assert_eq!(skip_of(&w, "sub"), Some(SkipReason::Submodule));
        let changes = store.changed(&w).await.unwrap();
        assert_eq!(unknown_paths(&changes), ["sub/a.c"]);
        all_ok(&restore_all(&store, &w).await);
        assert_eq!(std::fs::read(f.repo.join("sub/a.c")).unwrap(), b"int a;");
    });
}

fn loose(f: &Fixture, id: &str) -> PathBuf {
    f.session
        .join(STORE_DIR)
        .join("objects")
        .join(&id[..2])
        .join(&id[2..])
}

/// A file changes to the bytes of an object an earlier snapshot holds between the first hash and the write,
/// and is then dropped as changed-while-read. The earlier object stays.
#[test]
fn r23_an_object_an_earlier_snapshot_holds_is_never_removed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("keep", b"k")]);
        let old: &[u8] = b"the only copy of an unsaved draft";
        write(&f.repo.join("a.txt"), old);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        store.snapshot().await.unwrap();
        let old_id = git(&f.repo, &["hash-object", "a.txt"]);
        assert!(loose(&f, &old_id).exists());
        write(&f.repo.join("a.txt"), b"newer");
        let file = f.repo.join("a.txt");
        *BEFORE_WRITE.lock().unwrap() = Some(Box::new(move || {
            std::fs::write(&file, b"the only copy of an unsaved draft").unwrap()
        }));
        let end = store.snapshot().await.unwrap();
        *BEFORE_WRITE.lock().unwrap() = None;
        assert_eq!(skip_reason(&end, "a.txt"), Some(SkipReason::Unknown));
        assert!(
            loose(&f, &old_id).exists(),
            "the earlier snapshot's object was removed"
        );
    });
}

fn skip_reason(o: &SnapshotOutcome, path: &str) -> Option<SkipReason> {
    o.skipped.iter().find(|s| s.path == path).map(|s| s.reason)
}

/// A write batch that fails after storing a swapped-in outside secret keeps no object it created.
#[cfg(unix)]
#[test]
fn r23_a_failed_write_batch_keeps_no_object() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("f1.txt", b"one"), ("f2.txt", b"two")]);
        let secret = f.outside.join("secret");
        write(&secret, b"OUTSIDE SECRET, NEVER STORED");
        let secret_id = git(&f.repo, &["hash-object", secret.to_str().unwrap()]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        store.snapshot().await.unwrap();
        write(&f.repo.join("f1.txt"), b"one, changed");
        write(&f.repo.join("f2.txt"), b"two, changed");
        let (f1, f2, target) = (f.repo.join("f1.txt"), f.repo.join("f2.txt"), secret.clone());
        *BEFORE_WRITE.lock().unwrap() = Some(Box::new(move || {
            if f1.symlink_metadata().is_ok_and(|m| m.is_file()) {
                std::fs::remove_file(&f1).unwrap();
                std::os::unix::fs::symlink(&target, &f1).unwrap();
                std::fs::remove_file(&f2).unwrap();
            }
        }));
        let r = store.snapshot().await;
        *BEFORE_WRITE.lock().unwrap() = None;
        let end = r.expect("the pass goes on without the files that moved");
        let paths = ["f1.txt".to_owned(), "f2.txt".to_owned()];
        for path in &paths {
            assert_eq!(skip_reason(&end, path), Some(SkipReason::Unknown));
        }
        let held = store.tree_entries(&end.tree, &paths).await.unwrap();
        assert!(held.iter().all(Option::is_none), "{held:?}");
        assert!(
            !loose(&f, &secret_id).exists(),
            "the outside secret was kept"
        );
        let leftovers: Vec<_> = std::fs::read_dir(f.session.join(STORE_DIR))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("incoming-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    });
}

/// A write batch that fails with no file moved fails the pass, and keeps no object it created.
#[test]
fn a_write_error_with_no_file_moved_fails_the_pass_and_keeps_no_object() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    rt().block_on(async {
        let f = fixture(&[("f1.txt", b"one"), ("f2.txt", b"two")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        store.snapshot().await.unwrap();
        write(&f.repo.join("f1.txt"), b"one, changed");
        write(&f.repo.join("f2.txt"), b"two, changed");
        let id1 = git(&f.repo, &["hash-object", "f1.txt"]);
        let id2 = git(&f.repo, &["hash-object", "f2.txt"]);
        assert_ne!(id1[..2], id2[..2]);
        let store_dir = f.session.join(STORE_DIR);
        let incoming = move || -> Vec<PathBuf> {
            std::fs::read_dir(&store_dir)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("incoming-"))
                .map(|e| e.path())
                .collect()
        };
        let folders = incoming.clone();
        // A plain file where the second object's folder goes: git stores the first object, then stops.
        *BEFORE_WRITE.lock().unwrap() = Some(Box::new(move || {
            let folders = folders();
            assert_eq!(folders.len(), 1);
            std::fs::write(folders[0].join(&id2[..2]), b"").unwrap();
        }));
        let r = store.snapshot().await;
        *BEFORE_WRITE.lock().unwrap() = None;
        assert!(r.is_err(), "{r:?}");
        assert!(!loose(&f, &id1).exists(), "the first object was kept");
        assert!(incoming().is_empty(), "{:?}", incoming());
    });
}

/// R-23 defence in depth: a file whose ctime or birth time is not later than the window start is never deleted, even
/// when a tree says it is absent.
#[test]
fn r23_a_file_older_than_the_window_is_never_deleted() {
    rt().block_on(async {
        let f = fixture(&[("keep", b"k")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let start = store.snapshot().await.unwrap();
        write(&f.repo.join("old.txt"), b"made before the window");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let r = store
            .restore(&start.tree, &["old.txt".to_owned()], Utc::now())
            .await
            .unwrap();
        let err = format!("{:#}", r[0].1.as_ref().unwrap_err());
        assert!(err.contains("before the turn"), "{err}");
        assert!(f.repo.join("old.txt").exists());
        // A file made after the window start is deleted.
        let at = Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        write(&f.repo.join("new.txt"), b"made in the window");
        all_ok(
            &store
                .restore(&start.tree, &["new.txt".to_owned()], at)
                .await
                .unwrap(),
        );
        assert!(!f.repo.join("new.txt").exists());
    });
}

/// The current state of a path below a link is Unknown, never Absent; ENOENT is Absent.
#[cfg(unix)]
#[test]
fn r23_current_state_below_a_link_is_unknown() {
    rt().block_on(async {
        let f = fixture(&[("d/x", b"inside")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        std::fs::rename(f.repo.join("d"), f.repo.join("d.moved")).unwrap();
        std::os::unix::fs::symlink(&f.outside, f.repo.join("d")).unwrap();
        let now = store
            .hash_current(&["d/x".to_owned(), "nope".to_owned(), "d".to_owned()])
            .await
            .unwrap();
        assert_eq!(now[0], PathState::Unknown);
        assert_eq!(now[1], PathState::Absent);
        assert!(matches!(now[2], PathState::Present(..)), "{now:?}");
    });
}

/// The warm-pass budget (400 ms) on a large real repo: `FUIGO_SNAPSHOT_BENCH_REPO=<checkout> cargo test ... --ignored`.
#[test]
#[ignore = "timing; needs FUIGO_SNAPSHOT_BENCH_REPO"]
fn warm_snapshot_pass_on_a_large_repo() {
    let Some(repo) = std::env::var_os("FUIGO_SNAPSHOT_BENCH_REPO") else {
        return;
    };
    rt().block_on(async {
        let session = TempDir::new().unwrap();
        let store = ShellSnapshotStore::open(session.path(), Path::new(&repo))
            .await
            .unwrap();
        let t = std::time::Instant::now();
        store.snapshot().await.unwrap();
        let cold = t.elapsed();
        let mut warm = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            store.snapshot().await.unwrap();
            warm.push(t.elapsed().as_millis());
        }
        warm.sort();
        eprintln!(
            "snapshot bench: cold {} ms, warm {:?} ms (median {} ms, budget 400 ms)",
            cold.as_millis(),
            warm,
            warm[2]
        );
    });
}

/// Any error on the walk other than ENOENT is Unknown, never Absent (ENAMETOOLONG works as root).
#[cfg(unix)]
#[test]
fn r23_a_walk_error_is_unknown_never_absent() {
    rt().block_on(async {
        let f = fixture(&[("keep", b"k")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let long = "n".repeat(300);
        let now = store
            .hash_current(&[long.clone(), format!("{long}/x"), "gone".to_owned()])
            .await
            .unwrap();
        assert_eq!(
            now,
            [PathState::Unknown, PathState::Unknown, PathState::Absent]
        );
    });
}

// ---- R-432: the snapshot's git starts without a fork, and still never reaches the user's terminal. ----

#[cfg(unix)]
mod r432 {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    const PROBE: &str = "FUIGO_TEST_R432_PROBE";

    /// `hash-object` with a clean filter that notes whether it can open the terminal.
    fn filtered_git(f: &Fixture, note: &str) -> (std::process::Command, PathBuf) {
        let note = f.outside.join(note);
        let filter = format!(
            "if (: </dev/tty) 2>/dev/null; then echo tty; else echo none; fi >'{}'; cat",
            note.display()
        );
        write(&f.repo.join(".gitattributes"), b"*.f filter=probe\n");
        write(&f.repo.join("a.f"), b"a");
        let mut cmd = fuigo_tty_utils::git_command_in(&f.repo).unwrap();
        cmd.args(["-c", &format!("filter.probe.clean={filter}")])
            .args(["hash-object", "a.f"]);
        (cmd, note)
    }

    /// The body of the next test: it runs in a process whose controlling terminal is a real pty.
    #[test]
    fn terminal_probe() {
        if std::env::var_os(PROBE).is_none() {
            return;
        }
        std::fs::File::open("/dev/tty").expect("this process has a terminal");
        let f = fixture(&[]);
        let read = |note: PathBuf| std::fs::read_to_string(note).unwrap();

        // The control: the same git from a plain spawn does reach the terminal.
        let (cmd, note) = filtered_git(&f, "plain");
        let mut plain = Command::new(cmd.get_program());
        plain.args(cmd.get_args()).current_dir(&f.repo);
        assert!(plain.output().unwrap().status.success());
        assert_eq!(read(note), "tty\n");

        let (cmd, note) = filtered_git(&f, "snapshot");
        rt().block_on(async {
            tokio::time::timeout(Duration::from_secs(60), run(cmd.into(), None))
                .await
                .expect("git ended")
                .expect("git succeeded");
            assert_eq!(read(note), "none\n");
            let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
            store.snapshot().await.unwrap();
        });
        println!("r432 probe passed");
    }

    #[test]
    fn a_filter_in_the_snapshots_git_has_no_terminal() {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut probe = fuigo_test_support::env::child_command();
        probe
            .args(["--exact", "--nocapture"])
            .arg(format!(
                "{}::terminal_probe",
                module_path!().split_once("::").unwrap().1
            ))
            .env(PROBE, "1")
            .stdin(pty.slave);
        // SAFETY: both calls are async-signal-safe.
        unsafe {
            probe.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = probe.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("r432 probe passed"),
            "{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    thread_local! {
        static FORKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    extern "C" fn count_fork() {
        FORKS.with(|n| n.set(n.get() + 1));
    }

    /// `fork` runs the `atfork` handlers on the forking thread; `posix_spawn` runs none.
    #[test]
    fn a_snapshot_starts_git_without_a_fork() {
        // SAFETY: the handler only touches a const-initialised thread local.
        assert_eq!(
            unsafe { libc::pthread_atfork(Some(count_fork), None, None) },
            0
        );
        let f = fixture(&[("a.txt", b"a")]);
        let forks = || FORKS.with(std::cell::Cell::get);
        let mut hooked = Command::new("true");
        // SAFETY: the hook does nothing.
        unsafe { hooked.pre_exec(|| Ok(())) };
        assert!(hooked.status().unwrap().success());
        let before = forks();
        assert!(before > 0, "the counter sees a fork");
        rt().block_on(async {
            let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
            window(&store, || write(&f.repo.join("a.txt"), b"b")).await;
        });
        assert_eq!(forks(), before);
    }

    #[test]
    fn a_cancelled_git_is_killed_and_reaped() {
        let f = fixture(&[]);
        rt().block_on(async {
            let mut cmd = fuigo_tty_utils::git_command_in(&f.repo).unwrap();
            cmd.args(["hash-object", "--stdin"]);
            let mut child = detached_git::spawn(&cmd, true).unwrap();
            let pid = child.pid();
            // Held open: git waits for the end of its input until it is killed.
            let _stdin = child.stdin.take();
            tokio::time::timeout(Duration::from_millis(200), child.output(None))
                .await
                .expect_err("git still waits");
            let gone = async {
                // A zombie still answers signal 0.
                while nix::sys::signal::kill(pid, None).is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(30), gone)
                .await
                .expect("killed and reaped");
        });
    }

    fn count_forks() {
        // SAFETY: the handler only touches a const-initialised thread local.
        assert_eq!(
            unsafe { libc::pthread_atfork(Some(count_fork), None, None) },
            0
        );
    }

    /// Only the `fork` path's hook can reset the child's OOM score, so a process that asks for that forks.
    #[test]
    fn a_snapshot_forks_when_the_childs_oom_score_is_to_be_reset() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        // SAFETY: this process runs only this test.
        unsafe { std::env::set_var(fuigo_tty_utils::RESET_CHILD_OOM_ENV, "1") };
        count_forks();
        let f = fixture(&[("a.txt", b"a")]);
        let before = FORKS.with(std::cell::Cell::get);
        rt().block_on(async {
            let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
            let w = window(&store, || write(&f.repo.join("a.txt"), b"b")).await;
            let changes = store.changed(&w).await.unwrap();
            assert_eq!(paths(&changes), ["a.txt"]);
            all_ok(&restore_all(&store, &w).await);
            assert_eq!(std::fs::read(f.repo.join("a.txt")).unwrap(), b"a");
        });
        assert!(FORKS.with(std::cell::Cell::get) > before);
    }

    /// A git whose session is another's, or not known, is gone before `fork` starts it again.
    #[test]
    fn a_git_without_a_confirmed_session_is_reaped_before_the_next_start() {
        use nix::errno::Errno;
        use nix::unistd::Pid;
        count_forks();
        rt().block_on(async {
            for answer in [Ok(Pid::from_raw(1)), Err(Errno::ESRCH)] {
                let (tx, rx) = std::sync::mpsc::channel();
                detached_git::SESSION_ANSWER.set(Some(Box::new(move |pid| {
                    tx.send(pid).unwrap();
                    answer
                })));
                let mut endless = Command::new("sleep");
                endless.arg("600");
                let started = detached_git::spawn(&endless, false);
                assert!(started.is_err(), "{answer:?}");
                let first = rx.try_recv().expect("the session was checked");
                // By `spawn` itself, not by a thread that may come later. A zombie still answers signal 0.
                assert_eq!(detached_git::REAPED_HERE.get(), Some(first));
                assert_eq!(nix::sys::signal::kill(first, None), Err(Errno::ESRCH));

                detached_git::SESSION_ANSWER.set(Some(Box::new(move |_| answer)));
                let before = FORKS.with(std::cell::Cell::get);
                let mut echo = Command::new("echo");
                echo.arg("ok");
                fuigo_tty_utils::detach_std_command(&mut echo);
                assert_eq!(run(echo.into(), None).await.unwrap(), b"ok\n");
                assert!(FORKS.with(std::cell::Cell::get) > before, "{answer:?}");
            }
        });
    }

    /// The mask is the starting thread's, as for a child std starts.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_snapshots_git_inherits_the_signal_mask() {
        use nix::sys::signal::{SigSet, Signal};
        SigSet::from(Signal::SIGUSR1).thread_block().unwrap();
        let mask = || {
            let mut grep = Command::new("grep");
            grep.args(["SigBlk", "/proc/self/status"]);
            grep
        };
        let expected = mask().output().unwrap().stdout;
        assert_ne!(expected, b"SigBlk:\t0000000000000000\n", "premise");
        assert_eq!(rt().block_on(run(mask().into(), None)).unwrap(), expected);
    }

    /// Without room for a reaping thread, the dropped git is reaped by the thread that drops it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dropped_git_is_reaped_when_no_thread_can_start() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        rt().block_on(async {
            let mut endless = Command::new("sleep");
            endless.arg("600");
            let child = detached_git::spawn(&endless, false).unwrap();
            let pid = child.pid();
            let mut room = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: both calls only read or write `room`; this process runs only this test.
            unsafe {
                assert_eq!(libc::getrlimit(libc::RLIMIT_AS, &mut room), 0);
                let none = libc::rlimit {
                    rlim_cur: 0,
                    ..room
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_AS, &none), 0);
            }
            let no_thread = std::thread::Builder::new().spawn(|| ()).is_err();
            drop(child);
            // SAFETY: as above.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &room) }, 0);
            assert!(no_thread, "premise: no thread can start");
            assert_eq!(
                nix::sys::signal::kill(pid, None),
                Err(nix::errno::Errno::ESRCH)
            );
        });
    }
}

/// Windows keeps a file's birth time when a file of the same name is deleted and made again within seconds
/// (tunnelling). A file a command made, removed and made again is still saved before restore deletes it.
#[cfg(windows)]
#[test]
fn a_tunnelled_birth_time_file_is_saved_before_delete() {
    rt().block_on(async {
        let f = fixture(&[("keep.txt", b"k")]);
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            write(&f.repo.join("t.txt"), b"first");
            std::fs::remove_file(f.repo.join("t.txt")).unwrap();
            write(&f.repo.join("t.txt"), b"second");
        })
        .await;
        let saved = store.save_copies(&["t.txt".to_owned()]).await.unwrap();
        let (_, id) = saved[0].clone().unwrap().expect("t.txt was there to save");
        all_ok(&restore_all(&store, &w).await);
        assert!(!f.repo.join("t.txt").exists());
        assert_eq!(
            store.read_blobs(&[id.as_str()]).await.unwrap()[&id],
            b"second"
        );
        assert_eq!(std::fs::read(f.repo.join("keep.txt")).unwrap(), b"k");
    });
}

/// A restore over a file keeps that file's permission bits (a 0600 file stays 0600).
#[cfg(unix)]
#[test]
fn restore_keeps_the_permission_bits_of_the_file_it_replaces() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture(&[("a.txt", b"a0")]);
    let p = f.repo.join("a.txt");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || write(&p, b"a1")).await;
        let results = store
            .restore(&w.start_tree, &["a.txt".to_owned()], w.started_at)
            .await
            .unwrap();
        all_ok(&results);
    });
    assert_eq!(std::fs::read(&p).unwrap(), b"a0");
    let mode = std::fs::metadata(&p).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// One file git cannot open costs only its own copy, not the copies of the files saved with it.
#[cfg(unix)]
#[test]
fn one_unreadable_file_does_not_cost_the_others_their_copy() {
    use std::os::unix::fs::PermissionsExt as _;
    let f = fixture(&[("a.txt", b"a"), ("b.txt", b"b")]);
    let locked = f.repo.join("a.txt");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&locked).is_ok() {
        eprintln!("skipped: this user reads every file");
        return;
    }
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let saved = store
            .save_copies(&["a.txt".to_owned(), "b.txt".to_owned()])
            .await
            .unwrap();
        assert!(saved[0].is_err(), "{saved:?}");
        assert!(matches!(&saved[1], Ok(Some(_))), "{saved:?}");
    });
}

/// A start pass right after a full pass, with nothing changed in between, is that pass (HEAD read again); every change a
/// full pass would see makes it a full pass, with the tree a full pass makes.
#[cfg(unix)]
#[test]
fn a_pass_with_nothing_changed_reuses_the_last_and_any_change_is_seen() {
    let f = fixture(&[
        ("a.txt", b"a0"),
        ("d/b.txt", b"b0"),
        (".gitignore", b"*.log\nbuild/\n"),
    ]);
    std::fs::create_dir_all(f.repo.join("empty")).unwrap();
    write(&f.repo.join("build/out.o"), b"o");
    let reused = |store: &ShellSnapshotStore| {
        store
            .state
            .try_lock()
            .map(|st| st.reused)
            .unwrap_or_default()
    };
    type Change = Box<dyn Fn(&Path)>;
    let changes: Vec<(&str, Change)> = vec![
        (
            "a new file in a folder that was empty",
            Box::new(|r| write(&r.join("empty/new.txt"), b"n")),
        ),
        (
            "a new file at the top",
            Box::new(|r| write(&r.join("top.txt"), b"t")),
        ),
        (
            "a new folder holding a file",
            Box::new(|r| write(&r.join("e/f/g.txt"), b"g")),
        ),
        (
            "a file rewritten with its old size and mtime",
            Box::new(|r| {
                let p = r.join("a.txt");
                let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
                std::fs::write(&p, b"a9").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
            }),
        ),
        (
            "a file deleted",
            Box::new(|r| std::fs::remove_file(r.join("d/b.txt")).unwrap()),
        ),
        (
            "an ignored file added to the index",
            Box::new(|r| {
                write(&r.join("y.log"), b"y");
                git(r, &["add", "-f", "y.log"]);
            }),
        ),
        (
            "a file replaced by a link",
            Box::new(|r| {
                std::fs::remove_file(r.join("top.txt")).unwrap();
                std::os::unix::fs::symlink("a.txt", r.join("top.txt")).unwrap();
            }),
        ),
    ];
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let first = store.snapshot().await.unwrap();
        // Churn inside an ignored folder is no change, as for a full pass.
        write(&f.repo.join("build/out.o"), b"o2");
        let again = store.snapshot_reusing().await.unwrap();
        assert_eq!(again, first);
        assert_eq!(reused(&store), 1);
        for (what, change) in changes {
            let before = store.snapshot().await.unwrap();
            change(&f.repo);
            let n = reused(&store);
            let now = store.snapshot_reusing().await.unwrap();
            assert_eq!(reused(&store), n, "{what}: not reused");
            let full = store.snapshot().await.unwrap();
            assert_eq!(now.tree, full.tree, "{what}");
            assert_ne!(now.tree, before.tree, "{what}");
        }
    });
}

/// A folder git shows as ignored only because all it holds is ignored can gain a file git lists: the next start pass
/// sees it.
#[cfg(unix)]
#[test]
fn a_new_file_in_a_folder_of_ignored_files_is_seen() {
    // Each case alone, so one folder no rule names cannot hide the other: (rules, an ignored file, the file that appears).
    // `bar/*` names the folder's contents, not the folder, and its exception lists a new file there.
    for (rules, ignored, new) in [
        (&b"*.log\nbuild/\n"[..], "logs/a.log", "logs/new.rs"),
        (&b"bar/*\n!bar/keep.rs\n"[..], "bar/out.o", "bar/keep.rs"),
    ] {
        let f = fixture(&[(".gitignore", rules)]);
        // One ignored folder a rule names (the first case), and one no rule names.
        write(&f.repo.join("build/out.o"), b"o");
        write(&f.repo.join(ignored), b"l");
        rt().block_on(async {
            let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
            std::thread::sleep(Duration::from_millis(20));
            store.snapshot().await.unwrap();
            write(&f.repo.join(new), b"n");
            let now = store.snapshot_reusing().await.unwrap();
            assert!(
                tree_paths(&f, &now.tree).contains(&new.to_owned()),
                "{new}: {:?}",
                tree_paths(&f, &now.tree)
            );
        });
    }
}

/// Ignore rules also come from files the walk does not see as listed ones: one above the session folder, one that is
/// itself ignored, `info/exclude`, and the file `core.excludesFile` names. A change to any is a full pass.
#[cfg(unix)]
#[test]
fn a_change_to_an_ignore_rule_anywhere_is_seen() {
    let f = fixture(&[("sub/a.txt", b"a"), (".gitignore", b"*.log\n")]);
    let global = f.repo.parent().unwrap().join("my-ignores");
    write(&global, b"*.glob\n");
    git(
        &f.repo,
        &["config", "core.excludesFile", global.to_str().unwrap()],
    );
    write(&f.repo.join("sub/.gitignore"), b".gitignore\n*.own\n");
    for name in ["x.log", "x.glob", "x.own", "x.info"] {
        write(&f.repo.join("sub").join(name), b"x");
    }
    write(&f.repo.join(".git/info/exclude"), b"*.info\n");
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo.join("sub"))
            .await
            .unwrap();
        for (rules, text, shown) in [
            (f.repo.join(".gitignore"), "#\n", "sub/x.log"),
            (global.clone(), "#\n", "sub/x.glob"),
            (f.repo.join("sub/.gitignore"), ".gitignore\n", "sub/x.own"),
            (f.repo.join(".git/info/exclude"), "#\n", "sub/x.info"),
        ] {
            // Past the timestamp tick of the last write, so the pass can be proven.
            std::thread::sleep(Duration::from_millis(20));
            let last = store.snapshot().await.unwrap();
            let n = store.state.lock().await.reused;
            assert_eq!(store.snapshot_reusing().await.unwrap(), last);
            assert_eq!(store.state.lock().await.reused, n + 1, "{shown}");
            assert!(!tree_paths(&f, &last.tree).contains(&shown.to_owned()));
            write(&rules, text.as_bytes());
            let now = store.snapshot_reusing().await.unwrap();
            assert!(
                tree_paths(&f, &now.tree).contains(&shown.to_owned()),
                "{shown}"
            );
        }
    });
}

/// A file saved while a pass was reading it is unknown to that pass only: the next start pass reads it, and never
/// reuses the pass that missed it.
#[cfg(unix)]
#[test]
fn a_file_saved_while_a_pass_read_it_is_read_by_the_next_start_pass() {
    // The hook is process-wide.
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let f = fixture(&[("a.txt", b"a"), ("notes.md", b"n0")]);
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let notes = f.repo.join("notes.md");
        *BEFORE_HASH.lock().unwrap() = Some(Box::new(move || write(&notes, b"the user's edit")));
        let first = store.snapshot().await.unwrap();
        *BEFORE_HASH.lock().unwrap() = None;
        assert!(first.skipped.iter().any(|s| s.path == "notes.md"));
        let next = store.snapshot_reusing().await.unwrap();
        assert!(next.skipped.is_empty(), "{:?}", next.skipped);
        assert!(tree_paths(&f, &next.tree).contains(&"notes.md".to_owned()));
    });
}

/// A file left out because an attribute names a filter for it is read once the attribute is gone, wherever it was set.
#[cfg(unix)]
#[test]
fn a_file_no_longer_filtered_is_read_by_the_next_start_pass() {
    let f = fixture(&[("a.txt", b"a"), ("x.bin", b"x")]);
    let attributes = f.repo.join(".git/info/attributes");
    write(&attributes, b"*.bin filter=other\n");
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let first = store.snapshot().await.unwrap();
        assert!(first.skipped.iter().any(|s| s.path == "x.bin"));
        write(&attributes, b"");
        let next = store.snapshot_reusing().await.unwrap();
        assert!(tree_paths(&f, &next.tree).contains(&"x.bin".to_owned()));
    });
}

/// A restore of more files than one git call reads brings every one back.
#[test]
fn a_restore_of_many_files_brings_every_one_back() {
    let names: Vec<String> = (0..RESTORE_READ_GROUP + 6)
        .map(|i| format!("f{i:03}.txt"))
        .collect();
    let f = fixture(&[]);
    for n in &names {
        write(&f.repo.join(n), format!("{n} before").as_bytes());
    }
    rt().block_on(async {
        let store = ShellSnapshotStore::open(&f.session, &f.repo).await.unwrap();
        let w = window(&store, || {
            for n in &names {
                write(&f.repo.join(n), b"after");
            }
        })
        .await;
        let results = store
            .restore(&w.start_tree, &names, w.started_at)
            .await
            .unwrap();
        all_ok(&results);
    });
    for n in &names {
        assert_eq!(
            std::fs::read(f.repo.join(n)).unwrap(),
            format!("{n} before").as_bytes()
        );
    }
}
