use super::common::*;

fn wait_for_record(harness: &mut PtyHarness, record: &str) {
    harness
        .wait_until(record, Duration::from_secs(60), |h| {
            if cfg!(windows) {
                h.contains_full_text(record)
            } else {
                h.raw_output()
                    .windows(record.len())
                    .any(|bytes| bytes == record.as_bytes())
            }
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "PTY e2e; run the owning pty_e2e_smoke Cargo test with --ignored"]
async fn reader_conversation_writes_plain_records_and_keeps_history_on_failed_switch() {
    let content = ContentController::start().await.expect("start content");
    let file = content.home().join("sample.txt");
    std::fs::write(&file, "old line\n").unwrap();
    let target = dunce::canonicalize(&file).unwrap();
    let _edit = expect_tool_turn(
        &content,
        "edit_sample",
        "search_replace",
        json!({
            "file_path": target.to_string_lossy(),
            "old_string": "old line",
            "new_string": "new line",
        })
        .to_string(),
    );
    content.set_response("The fixture changed.\nHere is the result.");
    content.set_chunk_delay(Some(Duration::from_millis(30)));

    let mut harness = PtyHarness::spawn_with_content_env_in_dir(
        &pager_binary().unwrap(),
        DEFAULT_ROWS,
        DEFAULT_COLS,
        &content,
        &["--screen-reader", "--trust", "Update the sample file"],
        &[("FUIGO_SCREEN_MODE_SWITCH", "exec")],
        Some(content.home()),
    )
    .unwrap();
    harness.set_respond_to_queries(false);
    wait_for_record(&mut harness, "Screen reader (preview).");
    wait_for_record(&mut harness, "Selected option");
    wait_for_record(&mut harness, "No, reject");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old line\n");
    harness.update(Duration::from_millis(1100));
    harness.inject_keys(b"\r").unwrap();
    wait_for_record(&mut harness, "Tool finished Edit");
    wait_for_record(&mut harness, "Removed old line");
    wait_for_record(&mut harness, "Added new line");
    wait_for_record(&mut harness, "Assistant The fixture changed.");
    wait_for_record(&mut harness, "Reply complete");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap().lines().next(),
        Some("new line")
    );

    let failure = ScriptedResponse::json(
        400,
        json!({
            "error": { "message": "Fixture request refused", "type": "invalid_request_error" }
        }),
    );
    let _error =
        content.expect_agent_turn_with_responses("refused request", failure.clone(), failure);
    inject_keys_paced(&mut harness, b"Try the next request\r");
    wait_for_record(&mut harness, "Fixture request refused");
    let end = harness.raw_output().len();
    if !cfg!(windows) {
        harness.inject_keys(b"\x15").unwrap();
        inject_keys_paced(&mut harness, b"Draft stays");
        harness.inject_keys(b"\x10").unwrap();
        inject_keys_paced(&mut harness, b"minimal");
        wait_for_record(&mut harness, "Filter minimal.");
        harness.update(Duration::from_millis(400));
        harness.inject_keys(b"\r").unwrap();
        wait_for_record(&mut harness, "Could not switch to minimal");
        assert!(harness.contains_full_text("The fixture changed."));
        let after = &harness.raw_output()[end..];
        assert!(!after.windows(4).any(|bytes| bytes == b"\x1b[2J"));
        assert!(!after.windows(3).any(|bytes| bytes == b"\x1b[H"));
        let since = harness.raw_output().len();
        harness.inject_keys(b"\x1b[17~").unwrap();
        harness
            .wait_until("draft readback", Duration::from_secs(10), |h| {
                h.raw_output()[since..]
                    .windows(b"Draft stays".len())
                    .any(|bytes| bytes == b"Draft stays")
            })
            .unwrap();
        harness.inject_keys(b"\x15").unwrap();
    }
    inject_keys_paced(&mut harness, b"/quit\r");
    assert_eq!(
        harness
            .wait_for_exit_and_drain(Duration::from_secs(30), Duration::from_secs(2))
            .unwrap(),
        0
    );

    if !cfg!(windows) {
        let raw = harness.raw_output();
        let end = raw
            .windows(8)
            .rposition(|bytes| bytes == b"\x1b[?2004l")
            .expect("paste restored");
        let body = &raw[..end];
        let begin = body
            .windows(8)
            .position(|bytes| bytes == b"\x1b[?2004h")
            .expect("paste enabled");
        assert_plain(&body[..begin]);
        let rest = &body[begin + 8..];
        let probe = rest
            .windows(4)
            .position(|bytes| bytes == b"\x1b[6n")
            .expect("explicit visual handoff probe");
        assert_plain(&rest[..probe]);
        assert_plain(&rest[probe + 4..]);
        assert_plain(&raw[end + 8..]);
        assert!(
            rest.windows(b"Assistant The fixture changed.\r\n".len())
                .any(|bytes| bytes == b"Assistant The fixture changed.\r\n")
        );
    }
}

fn assert_plain(bytes: &[u8]) {
    let mut lines = std::str::from_utf8(bytes)
        .expect("UTF-8 terminal output")
        .split_inclusive("\r\n");
    assert!(
        lines.all(|line| line.strip_suffix("\r\n").is_some_and(|text| {
            !text
                .chars()
                .any(|c| c.is_control() || ('\u{2500}'..='\u{257f}').contains(&c))
        })),
        "unexpected terminal output {bytes:?}"
    );
}
