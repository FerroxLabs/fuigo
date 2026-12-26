use super::*;

// `expire_now`/`expire_now_forced` live in `crate::test_support` so the
// GC integration tests (`gc/integration_tests.rs`) can share them.
use crate::test_support::{expire_now, expire_now_forced};

/// Runs a pass whose gate has no time at all over one expiring worktree (plus `strays` other expiring ones sharing
/// the database) and returns that worktree's path with the report.
fn pass_with_no_time_for_the_gate(
    strays: usize,
) -> (crate::db::FuigoHomeFixture, PathBuf, GcReport) {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "no-time");
    for n in 0..strays {
        let _ = expiring_worktree(&db, &fx, &format!("stray-{n}"));
    }

    let report = run_pass(
        &db,
        &expire_now_forced(),
        Pass {
            gate_timeout: Duration::from_nanos(1),
            ..Default::default()
        },
        None,
        None,
    )
    .unwrap();
    // The fixture goes back too: dropping it would delete the worktree before the caller can check it survived.
    (fx, path, report)
}

/// The pass names the worktree it had no time for: exactly one `kept` entry for its path, with the gate-timeout
/// reason. Judged per path, not by a pass-wide total: another expiring record that lands in the same database
/// (a concurrent writer under host load) is judged by the same pass and would also be kept, which says nothing
/// about whether THIS worktree was counted once or twice.
fn assert_kept_once_as_timed_out(path: &Path, report: &GcReport) {
    let ours: Vec<&KeptWorktree> = report
        .kept
        .iter()
        .filter(|kept| kept.path == path.display().to_string())
        .collect();
    assert_eq!(ours.len(), 1, "one worktree, one entry: {:?}", report.kept);
    assert_eq!(ours[0].reason, KeepReason::GateTimedOut.to_string());
}

#[test]
fn a_candidate_the_pass_has_no_time_for_is_kept_and_named() {
    let (_fx, path, report) = pass_with_no_time_for_the_gate(0);

    assert_kept_once_as_timed_out(&path, &report);
    assert_eq!(report.expired_removed, 0);
    assert!(path.is_dir(), "a worktree nobody judged is still there");
}

/// The same pass with other expiring candidates in the database: each is kept and counted once, and ours is still
/// named exactly once. A pass-wide `== 1` fails here as left 2, right 1, which is what a stray record under host load
/// did to the original assertion.
#[test]
fn a_stray_candidate_does_not_change_how_ours_is_kept_and_named() {
    let (_fx, path, report) = pass_with_no_time_for_the_gate(1);

    assert_kept_once_as_timed_out(&path, &report);
    assert_eq!(report.expired_removed, 0);
    assert!(path.is_dir(), "a worktree nobody judged is still there");
    // Every candidate is counted exactly once: the tally equals the number of named entries, and covers both ours
    // and the stray (a further unexpected candidate would raise both sides together).
    let counted = report
        .kept_reasons
        .get("gate-timed-out")
        .copied()
        .unwrap_or(0);
    assert_eq!(counted, report.kept.len() as u64, "{:?}", report.kept);
    assert!(counted >= 2, "ours and the stray: {:?}", report.kept);
}

#[test]
fn a_worktree_entered_during_the_gate_is_kept() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "entered-late");

    let report = run_pass(
        &db,
        &expire_now(),
        Pass::default(),
        None,
        Some(&enter_worktree(&db, Entered::AfterGate)),
    )
    .unwrap();

    assert_eq!(report.skipped_alive, 1);
    assert_eq!(report.expired_removed, 0);
    assert!(path.is_dir(), "somebody is standing in it");
}

/// Work that appears in the worktree after the first verdict but before the
/// removal must not be lost: the pass re-judges the tree immediately before the
/// delete, so a file written (or a commit made) during the gate window flips
/// the verdict back to Keep. Liveness alone cannot see this — only the re-gate.
#[test]
fn work_appearing_during_the_gate_window_is_not_deleted() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "committed-late");

    let dirtied = path.clone();
    let dirty_mid_pass = move |at: Entered| {
        if at == Entered::AfterGate {
            std::fs::write(dirtied.join("late-work.txt"), b"unsaved work").unwrap();
        }
    };
    let report = run_pass(
        &db,
        &expire_now(),
        Pass::default(),
        None,
        Some(&dirty_mid_pass),
    )
    .unwrap();

    assert_eq!(
        report.expired_removed, 0,
        "work that appeared mid-pass must not be deleted"
    );
    assert_eq!(report.kept_unsafe, 1);
    assert!(
        path.join("late-work.txt").exists(),
        "the late work survived"
    );
}

#[test]
fn a_record_the_first_re_check_rejects_is_never_put_through_the_gate() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "entered-early");

    let report = run_pass(
        &db,
        &expire_now(),
        Pass {
            gate_timeout: Duration::from_nanos(1),
            ..Default::default()
        },
        None,
        Some(&enter_worktree(&db, Entered::BeforeGate)),
    )
    .unwrap();

    assert_eq!(report.skipped_alive, 1);
    assert!(
        report.kept_reasons.is_empty(),
        "the gate ran for a record already rejected: {:?}",
        report.kept_reasons
    );
    assert!(path.is_dir());
}

fn enter_worktree(db: &WorktreeDb, when: Entered) -> impl Fn(Entered) + '_ {
    move |at| {
        if at != when {
            return;
        }
        for rec in db.list(&ListFilter::default()).unwrap() {
            let mut live = rec.clone();
            live.creator_pid = Some(std::process::id());
            db.register(&live).unwrap();
        }
    }
}

fn expiring_worktree(db: &WorktreeDb, fx: &crate::db::FuigoHomeFixture, name: &str) -> PathBuf {
    let path = crate::test_support::deletable_linked_worktree(&fx.home, name);
    db.register(&session_record(
        &format!("{name}-1"),
        path.clone(),
        fx.home.join("gate-source"),
        1,
        None,
    ))
    .unwrap();
    path
}

/// A worktree folder deleted by hand leaves a dead record AND a registration in the source repository. A gc pass that
/// drops the record must drop the registration too, or the path and branch stay claimed.
#[test]
fn gc_of_a_hand_deleted_worktree_also_drops_its_git_registration() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "hand-deleted");
    let registrations = fx.home.join("gate-source").join(".git").join("worktrees");
    assert!(
        registrations.is_dir() && registrations.read_dir().unwrap().count() == 1,
        "fixture: one registration"
    );

    std::fs::remove_dir_all(&path).unwrap();
    let report = gc_worktrees(
        &db,
        &GcOptions {
            dry_run: false,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(report.dead_removed, 1);
    assert!(
        db.get("hand-deleted-1").unwrap().is_none(),
        "the record is gone"
    );
    let left = registrations.read_dir().map(|d| d.count()).unwrap_or(0);
    assert_eq!(
        left, 0,
        "git must not keep a registration for a folder that no longer exists"
    );
}

/// 51.11: a worktree whose only untracked content is empty folders holds no work, so an expired one is reclaimed.
#[test]
fn gc_reclaims_an_expired_worktree_whose_only_extra_content_is_empty_folders() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = expiring_worktree(&db, &fx, "empty-dirs");
    std::fs::create_dir_all(path.join("build").join("out").join("deep")).unwrap();
    std::fs::create_dir_all(path.join("empty")).unwrap();

    let report = gc_worktrees(&db, &expire_now()).unwrap();

    assert_eq!(report.expired_removed, 1, "{report:?}");
    assert!(!path.exists());
}

#[test]
fn a_dry_run_does_not_move_where_the_next_pass_starts() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    let path = crate::test_support::deletable_linked_worktree(&fx.home, "previewed");
    db.register(&session_record(
        "previewed-1",
        path,
        fx.home.join("gate-source"),
        1,
        None,
    ))
    .unwrap();

    let _ = gc_worktrees(
        &db,
        &GcOptions {
            dry_run: true,
            ..expire_now_forced()
        },
    )
    .unwrap();

    assert_eq!(db.get_meta(META_LAST_AGE_CURSOR).unwrap(), None);
}

#[test]
fn a_pass_that_runs_out_of_time_resumes_where_it_stopped() {
    let fx = crate::db::FuigoHomeFixture::new();
    let db = WorktreeDb::open(&fx.home).unwrap();
    for id in ["older", "newer"] {
        std::fs::create_dir_all(fx.home.join(id)).unwrap();
        let at = if id == "older" { 1 } else { 2 };
        db.register(&session_record(id, fx.home.join(id), "/repo", at, Some(at)))
            .unwrap();
    }
    let no_time = expire_now_forced();
    let no_budget = Pass {
        budget: Duration::ZERO,
        ..Default::default()
    };

    let report = run_pass(&db, &no_time, no_budget, None, None).unwrap();

    assert_eq!(report.not_judged, 2, "no time to judge either of them");
    assert_eq!(
        db.get_meta(META_LAST_AGE_CURSOR).unwrap().as_deref(),
        Some("older"),
        "the row it stopped at, which is the oldest on a first pass"
    );
}

#[test]
fn a_pass_starts_at_the_row_the_last_one_stopped_at() {
    let ids = ["a", "b", "c"];

    assert_eq!(resume_at(&ids, None), 0, "no pass has run yet");
    assert_eq!(resume_at(&ids, Some("")), 0, "the last pass finished");
    assert_eq!(resume_at(&ids, Some("a")), 0);
    assert_eq!(resume_at(&ids, Some("b")), 1);
    assert_eq!(resume_at(&ids, Some("c")), 2);
    assert_eq!(resume_at(&ids, Some("gone")), 0, "the row was removed");
    assert_eq!(resume_at(&[], Some("a")), 0, "nothing to start from");
}

fn session_record(
    id: &str,
    path: impl Into<PathBuf>,
    source_repo: impl Into<PathBuf>,
    created_at: i64,
    last_accessed_at: Option<i64>,
) -> crate::db::WorktreeRecord {
    crate::db::WorktreeRecord {
        source_repo: source_repo.into(),
        created_at,
        last_accessed_at,
        ..crate::test_support::worktree_record(id, path)
    }
}

fn rec_at(path: &str, created_at: i64) -> crate::db::WorktreeRecord {
    session_record("r", path, "/repo", created_at, None)
}

#[test]
fn classify_covers_expiry_guards_and_kind_ttls() {
    let now = 1_000;
    let base = expire_now;

    let fresh = {
        let mut rec = rec_at("/no/such/wt", 1);
        rec.last_accessed_at = Some(now + 10);
        rec
    };
    let live_creator = {
        let mut rec = rec_at("/no/such/wt", 1);
        rec.creator_pid = Some(std::process::id());
        rec
    };
    let aged = {
        let mut rec = rec_at("/no/such/wt", 1);
        rec.last_accessed_at = Some(now - 100);
        rec
    };

    // Non-Unix PID probe is fail-closed (never alive), so a live pid can't guard there.
    let live_pid_verdict = if cfg!(unix) {
        Eligibility::Guarded
    } else {
        Eligibility::Reclaimable
    };

    let cases: Vec<(
        &str,
        crate::db::WorktreeRecord,
        Vec<PathBuf>,
        GcOptions,
        Eligibility,
    )> = vec![
        (
            "expired and unguarded",
            rec_at("/no/such/wt", 1),
            vec![],
            base(),
            Eligibility::Reclaimable,
        ),
        (
            "not yet expired",
            fresh,
            vec![],
            base(),
            Eligibility::NotYetExpired,
        ),
        (
            "live creator_pid guards it",
            live_creator,
            vec![],
            base(),
            live_pid_verdict,
        ),
        (
            "a live cwd within guards it",
            rec_at("/no/such/wt", 1),
            vec![PathBuf::from("/no/such/wt/sub")],
            base(),
            Eligibility::Guarded,
        ),
        (
            "an in-use path inside it keeps it",
            rec_at("/no/such/wt", 1),
            vec![],
            GcOptions {
                keep_worktrees_containing: vec![PathBuf::from("/no/such/wt/nested")],
                ..expire_now()
            },
            Eligibility::Guarded,
        ),
        (
            "grove dest cwd inside dest must guard without canonicalize",
            {
                let mut rec = rec_at("/tmp/nfs-wt", 1);
                rec.creation_mode = "grove-fuse".into();
                rec
            },
            vec![PathBuf::from("/tmp/nfs-wt/sub")],
            expire_now(),
            Eligibility::Guarded,
        ),
        #[cfg(target_os = "macos")]
        (
            "grove-fuse dest cwd via /tmp↔/private/tmp must guard without canonicalize",
            {
                let mut rec = rec_at("/tmp/nfs-wt", 1);
                rec.creation_mode = "grove-fuse".into();
                rec
            },
            vec![PathBuf::from("/private/tmp/nfs-wt/sub")],
            expire_now(),
            Eligibility::Guarded,
        ),
        #[cfg(target_os = "macos")]
        (
            "grove-nfs keep_worktrees_containing must not canonicalize the dest",
            {
                let mut rec = rec_at("/tmp/nfs-wt", 1);
                rec.creation_mode = "grove-nfs".into();
                rec
            },
            vec![],
            GcOptions {
                keep_worktrees_containing: vec![PathBuf::from("/private/tmp/nfs-wt/sub")],
                ..expire_now()
            },
            Eligibility::Guarded,
        ),
        (
            "never-expire kind",
            rec_at("/no/such/wt", 1),
            vec![],
            GcOptions {
                max_age_by_kind: [(WorktreeKind::Session, None)].into_iter().collect(),
                ..expire_now()
            },
            Eligibility::NeverExpires,
        ),
        (
            "kind ttl shorter than age expires",
            aged.clone(),
            vec![],
            GcOptions {
                max_age_secs: Some(10_000),
                max_age_by_kind: [(WorktreeKind::Session, Some(50))].into_iter().collect(),
                ..Default::default()
            },
            Eligibility::Reclaimable,
        ),
        (
            "kind ttl longer than age keeps",
            aged,
            vec![],
            GcOptions {
                max_age_secs: Some(10),
                max_age_by_kind: [(WorktreeKind::Session, Some(200))].into_iter().collect(),
                ..Default::default()
            },
            Eligibility::NotYetExpired,
        ),
    ];

    for (why, rec, live_cwds, opts, want) in cases {
        assert_eq!(classify(&rec, now, &live_cwds, &opts), want, "{why}");
    }
}

#[test]
fn effective_max_age_precedence() {
    let opts = GcOptions {
        max_age_secs: Some(100),
        max_age_by_kind: [
            (WorktreeKind::Subagent, Some(10)),
            (WorktreeKind::Pool, None),
            (WorktreeKind::Manual, None),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    assert_eq!(effective_max_age(&opts, WorktreeKind::Session), Some(100));
    assert_eq!(effective_max_age(&opts, WorktreeKind::Subagent), Some(10));
    assert_eq!(effective_max_age(&opts, WorktreeKind::Pool), None);
    assert_eq!(
        effective_max_age(&opts, WorktreeKind::Manual),
        None,
        "None in max_age_by_kind means never-expire"
    );
}

/// Seed an aged orphan pin (`refs/fuigo/worktrees/wt-orphan` in a fixture repo,
/// recorded in the grove's `pin_gc_orphans.json` and `daemon.db`). Returns the
/// repo path.
fn seed_aged_orphan_pin(fx: &mut crate::db::FuigoHomeFixture) -> std::path::PathBuf {
    use fuigo_test_utils::git::{git_commit_all, init_git_repo};

    let grove = fx.isolate_xdg_grove_data();
    let repo = fx.home.join("src-repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    std::fs::write(repo.join("f.txt"), "x").unwrap();
    git_commit_all(&repo, "c");
    let oid = {
        let mut cmd = std::process::Command::new("git");
        fuigo_tty_utils::detach_std_command(&mut cmd);
        let out = cmd
            .current_dir(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let pin = "refs/fuigo/worktrees/wt-orphan";
    let mut uref = std::process::Command::new("git");
    fuigo_tty_utils::detach_std_command(&mut uref);
    assert!(
        uref.current_dir(&repo)
            .args(["update-ref", pin, &oid])
            .status()
            .unwrap()
            .success()
    );

    let conn = rusqlite::Connection::open(grove.join("daemon.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wt_create_state (
            worktree_id TEXT PRIMARY KEY,
            phase TEXT NOT NULL,
            dest TEXT NOT NULL,
            source TEXT NOT NULL,
            orphan_seen_at INTEGER,
            updated_at INTEGER NOT NULL
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO wt_create_state(worktree_id, phase, dest, source, updated_at)
         VALUES ('wt-orphan', 'aborted', '/gone', ?1, 1)",
        rusqlite::params![repo.display().to_string()],
    )
    .unwrap();
    std::fs::write(
        grove.join("pin_gc_orphans.json"),
        serde_json::json!({
            "orphans": {
                "wt-orphan": {
                    "first_seen": 1,
                    "cycles": 1,
                    "source": repo,
                    "pin_ref": pin,
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    repo
}

#[test]
fn run_pass_prunes_orphan_grove_pins_after_grace() {
    fuigo_test_utils::require_git!();
    let mut fx = crate::db::FuigoHomeFixture::new();
    let repo = seed_aged_orphan_pin(&mut fx);
    let pin = "refs/fuigo/worktrees/wt-orphan";
    let db = WorktreeDb::open(&fx.home).unwrap();
    let report = run_pass(&db, &GcOptions::default(), Pass::default(), None, None).unwrap();
    assert!(
        report.pin_gc_examined >= 1,
        "production GC must invoke pin sweep: {report:?}"
    );
    assert_eq!(report.pin_gc_pruned, 1, "{report:?}");
    let mut show = std::process::Command::new("git");
    fuigo_tty_utils::detach_std_command(&mut show);
    let shown = show
        .current_dir(&repo)
        .args(["show-ref", "--verify", pin])
        .status()
        .unwrap();
    assert!(!shown.success(), "aged orphan pin must be deleted");
}

/// Regression: the pin sweep reads process-global env (`GROVE_DATA_DIR`,
/// `XDG_DATA_HOME`, `HOME`). A GC pass on a thread that does NOT hold the grove
/// env lock used to sweep whatever grove the fixture-owning test had
/// installed, pruning its orphan pin first; the owner's own pass then examined
/// an orphan whose pin was already gone and the failure showed up as
/// `examined 1, pruned 0` (intermittent, only when the passes interleaved).
#[test]
fn unfenced_gc_pass_cannot_sweep_a_fixture_owners_grove() {
    fuigo_test_utils::require_git!();
    let mut fx = crate::db::FuigoHomeFixture::new();
    let repo = seed_aged_orphan_pin(&mut fx);
    let pin = "refs/fuigo/worktrees/wt-orphan";

    let (tx, rx) = std::sync::mpsc::channel();
    let intruder = std::thread::spawn(move || {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = WorktreeDb::open(tmp.path()).unwrap();
        tx.send(()).unwrap();
        crate::api::gc::gc_worktrees(&db, &GcOptions::default()).unwrap()
    });
    rx.recv().unwrap();
    // Give the intruder ample time to sweep if nothing stops it.
    std::thread::sleep(std::time::Duration::from_millis(500));

    let db = WorktreeDb::open(&fx.home).unwrap();
    let report = run_pass(&db, &GcOptions::default(), Pass::default(), None, None).unwrap();
    assert_eq!(
        report.pin_gc_pruned, 1,
        "owner's pass must do the prune: {report:?}"
    );
    let mut show = std::process::Command::new("git");
    fuigo_tty_utils::detach_std_command(&mut show);
    assert!(
        !show
            .current_dir(&repo)
            .args(["show-ref", "--verify", pin])
            .status()
            .unwrap()
            .success()
    );
    drop(fx);
    let _ = intruder.join().unwrap();
}

#[test]
fn an_os_without_a_cwd_scan_frees_a_worktree_only_when_its_creator_is_gone() {
    let path = Path::new("/wt/unscanned");
    let own = crate::db::WorktreeRecord {
        creator_pid: Some(std::process::id()),
        ..crate::test_support::worktree_record("own", path)
    };
    assert_eq!(
        in_use_for_scan(&LiveCwdScan::Unsupported, path, Some(&own)),
        Some(InUse::Creator(std::process::id()))
    );
    #[cfg(unix)]
    {
        // A pid no process can hold (above the kernel's pid_max), so the creator is known gone.
        let dead = crate::db::WorktreeRecord {
            creator_pid: Some(i32::MAX as u32 - 1),
            ..crate::test_support::worktree_record("dead", path)
        };
        assert_eq!(
            in_use_for_scan(&LiveCwdScan::Unsupported, path, Some(&dead)),
            None
        );
    }
    let anonymous = crate::test_support::worktree_record("anon", path);
    assert_eq!(
        in_use_for_scan(&LiveCwdScan::Unsupported, path, Some(&anonymous)),
        Some(InUse::Unknown),
        "no known creator and no scan: busy"
    );
    assert_eq!(
        in_use_for_scan(&LiveCwdScan::Unsupported, path, None),
        Some(InUse::Unknown)
    );
}

#[test]
fn age_expiry_without_a_cwd_scan_leaves_a_worktree_with_no_known_creator() {
    let path = Path::new("/wt/unscanned");
    let anonymous = crate::test_support::worktree_record("anon", path);
    let owned = crate::db::WorktreeRecord {
        creator_pid: Some(1),
        ..crate::test_support::worktree_record("owned", path)
    };
    assert!(unscannable_without_creator(
        &LiveCwdScan::Unsupported,
        &anonymous
    ));
    assert!(!unscannable_without_creator(
        &LiveCwdScan::Unsupported,
        &owned
    ));
    assert!(!unscannable_without_creator(
        &LiveCwdScan::Ok(Vec::new()),
        &anonymous
    ));
}
