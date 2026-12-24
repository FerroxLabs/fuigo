// Per-test-case module for the `pty_e2e` integration test crate.
#[allow(unused_imports)]
use super::common::*;

/// A requirements pin that turns a feature off holds against the environment in the interactive terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_* Cargo test with --ignored (see Cargo.toml)"]
async fn pinned_feature_stays_off_in_the_terminal() {
    const TOOLS: [&str; 2] = ["send_message", "memory_search"];
    let pins = "[features]\npeer_messaging = false\n[memory]\nenabled = false\n";
    for (requirements, expected) in [("", &TOOLS[..]), (pins, &[])] {
        let content = ContentController::start().await.expect("start content");
        content.set_response(format!("{MOCK_RESPONSE_SENTINEL} done."));
        std::fs::write(
            content.sandbox().fuigo_home().join("requirements.toml"),
            requirements,
        )
        .expect("write the requirements file");
        let binary = pager_binary().expect("resolve pager binary");
        let mut harness = PtyHarness::spawn_with_content_env(
            &binary,
            DEFAULT_ROWS,
            DEFAULT_COLS,
            &content,
            &[PROMPT],
            &[("FUIGO_PEER_MESSAGING", "1"), ("FUIGO_MEMORY", "1")],
        )
        .expect("spawn pager with initial prompt");
        harness
            .wait_for_text(MOCK_RESPONSE_SENTINEL, Duration::from_secs(30))
            .expect("mock response");
        let bodies = content.request_bodies();
        let turns: Vec<Vec<&str>> = bodies
            .iter()
            .filter_map(|body| {
                let names: Vec<&str> = body["tools"]
                    .as_array()?
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().or(t["name"].as_str()))
                    .collect();
                names
                    .contains(&"read_file")
                    .then(|| TOOLS.into_iter().filter(|t| names.contains(t)).collect())
            })
            .collect();
        assert!(
            !turns.is_empty() && turns.iter().all(|tools| tools == expected),
            "requirements {requirements:?}: {turns:?}"
        );
        harness.quit().expect("clean quit");
    }
}
