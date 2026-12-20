// Per-test-case module for the `leader_pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

const TASK: &str = "zebra crossing";

/// The one session folder under the home's session store that holds a conversation.
fn session_dir(home: &std::path::Path) -> Option<std::path::PathBuf> {
    let buckets = std::fs::read_dir(home.join(".fuigo").join("sessions")).ok()?;
    buckets
        .flatten()
        .filter_map(|b| std::fs::read_dir(b.path()).ok())
        .flat_map(|rd| rd.flatten())
        .map(|e| e.path())
        .find(|p| {
            std::fs::read_to_string(p.join("updates.jsonl"))
                .is_ok_and(|s| s.contains(&turn_sentinel(1)))
        })
}

/// F1/B: window A has a session open, window B sees it on its dashboard. Ctrl+X, pressed again and again in B, deletes
/// nothing and says where the session is open. Once A has quit, the same keys in B delete it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "PTY e2e; run with cargo test -p fuigo-pager --test leader_pty_e2e -- --ignored --test-threads=1"]
async fn the_dashboard_never_deletes_a_session_open_in_another_window() {
    let content = ContentController::start().await.expect("start content");
    content.set_response(format!("{} first turn payload.", turn_sentinel(1)));
    let home = content.home().to_path_buf();
    let binary = pager_binary().expect("binary");
    let spawn = || -> PtyHarness {
        PtyHarness::spawn_with_content(
            &binary,
            DEFAULT_ROWS,
            DEFAULT_COLS,
            &content,
            &["--no-leader"],
        )
        .expect("spawn")
    };

    let mut a = spawn();
    a.wait_for_text(WELCOME_SCREEN_SENTINEL, LEADER_TIMEOUT)
        .expect("A welcome");
    a.inject_keys(format!("{TASK}\r").as_bytes())
        .expect("A submit");
    a.wait_for_text(&turn_sentinel(1), STREAM_TIMEOUT)
        .expect("A turn 1");
    a.wait_for_turn_idle(Duration::from_secs(60))
        .expect("A turn 1 finished");
    a.update(Duration::from_secs(2));
    let dir = session_dir(&home).expect("A's session is on disk");

    let mut b = spawn();
    b.wait_for_text(WELCOME_SCREEN_SENTINEL, LEADER_TIMEOUT)
        .expect("B welcome");
    b.inject_keys(b"\x1c").expect("B opens the dashboard");
    b.wait_for_text("+ New Agent", Duration::from_secs(20))
        .expect("B dashboard");
    let row = format!("Fuigo · pid {}", a.child_pid().expect("A pid"));
    b.wait_for_text(&row, Duration::from_secs(20))
        .unwrap_or_else(|e| panic!("B lists A's session: {e}\n{}", b.screen_contents()));
    // Directory grouping keeps the row visible when A quits and the idle row becomes inactive.
    b.inject_keys(b"\x07").expect("B groups by directory");
    b.update(Duration::from_millis(200));
    b.inject_keys(b"\x1b[B").expect("B selects A");
    b.wait_for_text(&turn_sentinel(1), Duration::from_secs(20))
        .expect("B peeks A's transcript");
    b.inject_keys(b"\x18").expect("B Ctrl+X");
    b.wait_for_text("Open in another Fuigo", Duration::from_secs(10))
        .unwrap_or_else(|e| panic!("B says where it runs: {e}\n{}", b.screen_contents()));
    for _ in 0..4 {
        b.inject_keys(b"\x18").expect("B Ctrl+X again");
        b.update(Duration::from_millis(150));
    }
    b.update(Duration::from_secs(2));
    assert!(
        dir.join("summary.json").is_file(),
        "B deleted a session A has open\n{}",
        b.screen_contents()
    );
    assert!(a.is_running().expect("A alive"));

    a.quit().expect("quit A");
    a.wait_for_exit_and_drain(Duration::from_secs(60), Duration::from_secs(1))
        .expect("A exits");
    b.wait_for_text_absent(&row, Duration::from_secs(20))
        .expect("A leaves the live roster");
    b.inject_keys(b"\x1b[B").expect("B selects the saved row");
    b.update(Duration::from_millis(200));
    let deadline = Instant::now() + Duration::from_secs(30);
    while dir.join("summary.json").is_file() && Instant::now() < deadline {
        b.inject_keys(b"\x18").expect("B Ctrl+X on a free session");
        b.update(Duration::from_millis(700));
    }
    assert!(
        !dir.exists(),
        "a free session is still deletable\n{}",
        b.screen_contents()
    );
    b.quit().expect("quit B");
}
