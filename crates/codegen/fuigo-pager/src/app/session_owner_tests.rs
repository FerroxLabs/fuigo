//! Who has a session open, asked of the real session store with a real second process.

use super::{SessionOwner, session_owner};

const HOLDER_DIR: &str = "FUIGO_TEST_SESSION_OWNER_DIR";
const HOLDER: &str = "app::roster::session_owner_tests::holder_process";

/// Not a test of its own: the process [`a_live_second_process_owns_the_session`] starts and kills.
#[tokio::test]
#[ignore = "run only as the child of a_live_second_process_owns_the_session"]
async fn holder_process() {
    let Some(dir) = std::env::var_os(HOLDER_DIR) else {
        return;
    };
    let _writer = fuigo_session_writer::SessionWriter::claim(
        "live-1",
        std::path::PathBuf::from(dir),
        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
    )
    .await
    .expect("take the session");
    println!("HOLDER_READY");
    std::thread::sleep(std::time::Duration::from_secs(120));
}

#[tokio::test]
async fn a_live_second_process_owns_the_session() {
    use std::io::BufRead as _;
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let mut home = crate::test_util::FuigoHomeFixture::new();
    let cwd = home.cwd_str();
    home.write_summary(&cwd, "live-1", serde_json::json!({}));
    #[expect(clippy::disallowed_methods, reason = "test-owned session lock fixture")]
    let dir = fuigo_config::sessions_cwd_dir(&cwd).join("live-1");
    assert_eq!(session_owner("live-1").await, SessionOwner::Free);
    assert!(
        !dir.join(fuigo_session_writer::lock::SESSION_WRITER_LOCK_FILE)
            .exists()
    );

    // Not enrolled in a process scope: this test kills and reaps it itself.
    #[allow(clippy::disallowed_methods)]
    let mut child = fuigo_test_support::env::child_command()
        .args([
            "--exact",
            HOLDER,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HOLDER_DIR, &dir)
        // The fixture's home: the clean child does not inherit it.
        .env("FUIGO_HOME", fuigo_config::fuigo_home())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn holder");
    let ready = std::io::BufReader::new(child.stdout.take().expect("stdout"))
        .lines()
        .any(|line| line.expect("line").contains("HOLDER_READY"));
    let while_live = session_owner("live-1").await;
    // The store refuses the delete too, whoever asks (1.0.51 as well): this is what keeps the data.
    let auth = std::sync::Arc::new(fuigo_shell::auth::AuthManager::new(
        &fuigo_config::fuigo_home(),
        fuigo_shell::auth::FuigoComConfig::default(),
    ));
    let delete = fuigo_shell::session::persistence::delete_session_history(
        "live-1",
        Some(&cwd),
        false,
        auth,
        None,
    )
    .await;
    child.kill().expect("kill holder");
    child.wait().expect("reap holder");

    assert!(ready, "the holder never took the session");
    assert_eq!(while_live, SessionOwner::Elsewhere);
    assert!(
        matches!(
            delete,
            Err(fuigo_shell::session::persistence::DeleteSessionError::HeldElsewhere)
        ),
        "{delete:?}"
    );
    assert!(
        dir.join("summary.json").is_file(),
        "the live session is gone"
    );
    assert_eq!(session_owner("live-1").await, SessionOwner::Free);
}

/// A lock that cannot be read is not "free"; a session that is not on disk has nothing to lose.
#[tokio::test]
async fn an_unreadable_lock_is_unknown_and_a_missing_session_is_free() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let mut home = crate::test_util::FuigoHomeFixture::new();
    let cwd = home.cwd_str();
    home.write_summary(&cwd, "unknown-lock", serde_json::json!({}));
    #[expect(clippy::disallowed_methods, reason = "test-owned session lock fixture")]
    let dir = fuigo_config::sessions_cwd_dir(&cwd).join("unknown-lock");
    std::fs::create_dir(dir.join(fuigo_session_writer::lock::SESSION_WRITER_LOCK_FILE))
        .expect("a lock path that cannot be opened for writing");
    assert_eq!(session_owner("unknown-lock").await, SessionOwner::Unknown);
    assert_eq!(session_owner("gone").await, SessionOwner::Free);
}
