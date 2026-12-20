//! R-120 (5): on Windows a timed-out helper's grandchild dies with it (the job object), not only `cmd`. Runs at the
//! Windows gate only. The grandchild writes `<marker>.started` at once and `<marker>.survived` about 3 s later; the
//! marker path travels as the server URL (`FUIGO_MCP_SERVER_URL`).

use super::*;

#[tokio::test]
async fn a_helper_past_its_budget_is_killed_with_its_whole_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("grandchild");
    let err = run_with_timeout(
        "start /b cmd /c echo x^>%FUIGO_MCP_SERVER_URL%.started ^& ping -n 4 127.0.0.1 ^>nul ^& echo x^>%FUIGO_MCP_SERVER_URL%.survived & ping -n 30 127.0.0.1 >nul",
        "srv",
        &marker.to_string_lossy(),
        Duration::from_secs(2),
    )
    .await
    .expect_err("timeout");
    assert_eq!(err, HeadersHelperError::Timeout(2));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let started = dir.path().join("grandchild.started");
    let survived = dir.path().join("grandchild.survived");
    assert!(
        started.exists(),
        "the grandchild never started: the test proves nothing"
    );
    assert!(
        !survived.exists(),
        "the helper's grandchild outlived the timeout"
    );
}
