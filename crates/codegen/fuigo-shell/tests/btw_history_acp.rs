//! Saved side answers are restored through ACP from the loaded session's existing history.
#[allow(dead_code)]
mod acp_harness;

use acp_harness::{
    AutoApproveClient, RPC_TIMEOUT, close_and_release, connect_client, ext_method, new_session,
    run_agent_test, spawn_agent_local,
};
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_shell::session::{info::Info, persistence::session_dir};
use serde_json::json;

#[test]
fn btw_history_reads_only_the_latest_five_answers_of_the_loaded_session() {
    run_agent_test(|cwd, _| async move {
        let (conn, _) = connect_client(AutoApproveClient, "btw-history", spawn_agent_local()).await;
        let session = new_session(&conn, &cwd).await;
        let other = new_session(&conn, &cwd).await;
        let path_for = |id: &acp::SessionId| {
            session_dir(&Info {
                id: id.clone(),
                cwd: cwd.display().to_string(),
            })
            .join("btw_history.jsonl")
        };
        let row = |id: &acp::SessionId, index: usize, success: bool| {
            json!({
                "btwSessionId": format!("btw-{index}"),
                "parentSessionId": id,
                "askedAt": "2026-01-01T12:00:00Z",
                "question": format!("question {index}"),
                "answer": format!("answer {index}"),
                "model": "test-model",
                "success": success,
            })
        };
        let history = path_for(&session);
        let mut bytes = (0..7)
            .map(|index| row(&session, index, true).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        bytes.push_str(&format!(
            "\n{}\n{}\n{{",
            row(&session, 7, false),
            row(&other, 8, true)
        ));
        close_and_release(&conn, &[&session, &other]).await;
        drop(conn);
        let writer = fuigo_session_writer::SessionWriter::try_claim(
            session.to_string(),
            history.parent().unwrap(),
        )
        .expect("claim the closed session for the fixture");
        writer
            .replace_atomic_sync("btw_history.jsonl", bytes.as_bytes())
            .expect("plant the saved answers and torn final record");
        drop(writer);

        let (conn, _) =
            connect_client(AutoApproveClient, "btw-history-resume", spawn_agent_local()).await;
        for id in [&session, &other] {
            tokio::time::timeout(
                RPC_TIMEOUT,
                conn.load_session(acp::LoadSessionRequest::new(id.clone(), cwd.clone())),
            )
            .await
            .expect("resume must respond")
            .expect("resume must succeed");
        }
        let restored =
            ext_method(&conn, "fuigo/btw/history", json!({ "sessionId": session })).await;
        let expected = (2..7)
            .rev()
            .map(|index| {
                json!({
                    "question": format!("question {index}"),
                    "answer": format!("answer {index}"),
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(restored, json!({ "answers": expected, "truncated": false }));
        assert_eq!(std::fs::read(&history).unwrap(), bytes.as_bytes());
        assert_eq!(
            ext_method(&conn, "fuigo/btw/history", json!({ "sessionId": other })).await,
            json!({ "answers": [], "truncated": false })
        );
        assert!(
            !path_for(&other).exists(),
            "reading missing history must not create it"
        );
    });
}
