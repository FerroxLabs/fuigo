//! Non-interactive sessions (`fuigo -p`, SDK) must not pay for dashboard-only side calls.
//! One real agent over ACP with the turn summary explicitly enabled, so only the non-interactive gate can suppress them.
//! The non-interactive session completes three turns without a turn-summary, title-refresh or model first-prompt title request.
//! An interactive session on the same agent still issues all three.
//! Without that explicit setting, the turn summary and title refresh also need a client that did not set
//! `fuigo/postTurnDisplay` to `false` at `initialize`.
#[allow(dead_code)]
mod acp_harness;

use acp_harness::{
    AutoApproveClient, RPC_TIMEOUT, close_and_release, connect_and_auth, connect_client_with_meta,
    prompt_turn, run_agent_test, spawn_agent_local,
};
use agent_client_protocol::{self as acp, Agent as _};
use fuigo_test_support::mock_server::LogEntry;
use serde_json::json;
use std::time::{Duration, Instant};

const INFERENCE_PATHS: [&str; 3] = ["/v1/chat/completions", "/v1/responses", "/v1/messages"];

async fn open_session(
    conn: &acp::ClientSideConnection,
    cwd: &std::path::Path,
    non_interactive: bool,
) -> acp::SessionId {
    tokio::time::timeout(
        RPC_TIMEOUT,
        conn.new_session(
            acp::NewSessionRequest::new(cwd.to_path_buf()).meta(
                json!({
                    "modelId": "test-model",
                    "startupHints": {
                        "nonInteractive": non_interactive,
                        "skipGitStatus": true,
                        "skipProjectLayout": true,
                    },
                })
                .as_object()
                .cloned(),
            ),
        ),
    )
    .await
    .expect("session/new timed out")
    .expect("session/new failed")
    .session_id
}

fn inference_for<'a>(requests: &'a [LogEntry], session: &acp::SessionId) -> Vec<&'a LogEntry> {
    requests
        .iter()
        .filter(|r| INFERENCE_PATHS.contains(&r.path.as_str()))
        .filter(|r| r.header("x-fuigo-session-id") == Some(&*session.0))
        .collect()
}

fn req_id(request: &LogEntry) -> &str {
    request.header("x-fuigo-req-id").unwrap_or_default()
}

/// The first-prompt title request forces its `session_title` function (Chat Completions or Responses shape).
fn is_model_title(request: &LogEntry) -> bool {
    request
        .body
        .as_ref()
        .and_then(|body| body["tools"].as_array())
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|t| t["function"]["name"] == "session_title" || t["name"] == "session_title")
        })
}

/// Three turns of an interactive session (a new one, or `load`ed) on a fresh agent whose client declared the display
/// capability as `declares`, or did not mention it.
async fn three_turns(
    cwd: &std::path::Path,
    declares: Option<bool>,
    load: Option<&acp::SessionId>,
) -> acp::SessionId {
    let meta = match declares {
        Some(value) => json!({ "fuigo/postTurnDisplay": value }),
        None => json!({}),
    };
    let (conn, _) = connect_client_with_meta(
        AutoApproveClient,
        "post-turn-display",
        spawn_agent_local(),
        meta.as_object().cloned().expect("object"),
    )
    .await;
    let session = match load {
        None => open_session(&conn, cwd, false).await,
        Some(session) => {
            let meta = json!({ "startupHints": { "nonInteractive": false } });
            let request = acp::LoadSessionRequest::new(session.clone(), cwd.to_path_buf())
                .meta(meta.as_object().cloned());
            tokio::time::timeout(RPC_TIMEOUT, conn.load_session(request))
                .await
                .expect("session/load timed out")
                .expect("session/load failed");
            session.clone()
        }
    };
    for round in 0..3 {
        prompt_turn(
            &conn,
            &session,
            &format!("Round {round}: reply DONE without using tools."),
        )
        .await;
    }
    // The side calls start at the last completion: give them time to reach the mock before the client goes away.
    tokio::time::sleep(Duration::from_secs(2)).await;
    close_and_release(&conn, &[&session]).await;
    session
}

/// (turn summary seen, title refresh seen)
fn post_turn_calls(requests: &[LogEntry], session: &acp::SessionId) -> (bool, bool) {
    let requests = inference_for(requests, session);
    assert!(requests.len() >= 3, "the turns must reach the model");
    let seen = |prefix: &str| requests.iter().any(|r| req_id(r).starts_with(prefix));
    (seen("fuigo-turn-summary-"), seen("fuigo-title-refresh-"))
}

#[test]
fn dashboard_side_calls_need_an_interactive_client_that_displays_them() {
    run_agent_test(|cwd, mock| async move {
        // run_agent_test pins the turn summary off; turn it back on before the agent resolves config (title refresh follows it)
        // SAFETY: the only other live threads are the mock's HTTP workers, which never read env.
        unsafe { std::env::set_var("FUIGO_TURN_SUMMARY", "true") };
        let (conn, _) = connect_and_auth(AutoApproveClient, "headless-side-calls").await;
        let headless = open_session(&conn, &cwd, true).await;
        let interactive = open_session(&conn, &cwd, false).await;
        // Three real user turns reach the first title-refresh checkpoint.
        for session in [&headless, &interactive] {
            for round in 0..3 {
                prompt_turn(
                    &conn,
                    session,
                    &format!("Round {round}: reply DONE without using tools."),
                )
                .await;
            }
        }

        // Positive control: the interactive session's calls arrive.
        // The headless session finished its turns first, so a regression there had longer to show up.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let requests = mock.requests();
            let interactive_requests = inference_for(&requests, &interactive);
            let seen = |prefix: &str| {
                interactive_requests
                    .iter()
                    .any(|r| req_id(r).starts_with(prefix))
            };
            if seen("fuigo-turn-summary-")
                && seen("fuigo-title-refresh-")
                && interactive_requests.iter().any(|r| is_model_title(r))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "interactive session did not issue its dashboard side calls: {:?}",
                interactive_requests
                    .iter()
                    .map(|r| (req_id(r).to_owned(), is_model_title(r)))
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Grace for a late headless call a regression would spawn at its last completion.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let requests = mock.requests();
        let headless_requests = inference_for(&requests, &headless);
        assert!(
            headless_requests.len() >= 3,
            "headless turns must still reach the model, saw {}",
            headless_requests.len()
        );
        // Report every violation at once, so a regression shows each dashboard call it re-enabled
        let violations: Vec<String> = headless_requests
            .iter()
            .filter_map(|request| {
                let id = req_id(request);
                if id.starts_with("fuigo-turn-summary-") {
                    Some(format!("turn summary ({id})"))
                } else if id.starts_with("fuigo-title-refresh-") {
                    Some(format!("title refresh ({id})"))
                } else if is_model_title(request) {
                    Some(format!("model first-prompt title ({id})"))
                } else if request.header("x-fuigo-turn-idx").is_none() {
                    Some(format!("unexpected side call ({id})"))
                } else {
                    None
                }
            })
            .collect();
        assert!(
            violations.is_empty(),
            "non-interactive session issued dashboard side calls: {violations:?}"
        );

        // `interactive` above declared nothing: an explicit "on" runs the calls anyway.
        // SAFETY: as above; every agent of this test resolves config on this thread, after the change.
        unsafe { std::env::remove_var("FUIGO_TURN_SUMMARY") };
        let undeclared = three_turns(&cwd, None, None).await;
        let declined = three_turns(&cwd, Some(false), None).await;
        let declined_calls = post_turn_calls(&mock.requests(), &declined);
        let declared = three_turns(&cwd, Some(true), None).await;
        three_turns(&cwd, Some(true), Some(&declined)).await;
        unsafe { std::env::set_var("FUIGO_TURN_SUMMARY", "false") };
        let switched_off = three_turns(&cwd, Some(true), None).await;
        let requests = mock.requests();
        assert_eq!(
            post_turn_calls(&requests, &declared),
            (true, true),
            "a client that displays them gets both"
        );
        // R-160: the mock is this agent's Flux host, so every call says what it is for.
        for request in inference_for(&requests, &declared) {
            let purpose = match req_id(request) {
                id if id.starts_with("fuigo-turn-summary-") => "turn_summary",
                id if id.starts_with("fuigo-title-refresh-") => "title_refresh",
                _ if is_model_title(request) => "title",
                _ => "answer",
            };
            let want = format!("fuigo-purpose:{purpose},fuigo-agent:main");
            assert_eq!(request.header("x-litellm-tags"), Some(want.as_str()));
        }
        // The title refresh must share the main turn's cached prefix, which starts with the tools.
        let calls = inference_for(&requests, &declared);
        let title = calls
            .iter()
            .position(|r| req_id(r).starts_with("fuigo-title-refresh-"))
            .expect("title refresh request");
        let main = calls[..title]
            .iter()
            .rfind(|r| r.header("x-fuigo-turn-idx").is_some())
            .expect("a main turn precedes the title refresh");
        let tools = |r: &LogEntry| r.body.as_ref().expect("JSON body")["tools"].clone();
        assert!(
            tools(main).as_array().is_some_and(|t| !t.is_empty()),
            "the main turn must send tools"
        );
        assert_eq!(
            tools(calls[title]),
            tools(main),
            "title refresh must send the main turn's tools"
        );
        assert_eq!(
            post_turn_calls(&requests, &undeclared),
            (true, true),
            "a client that declared nothing gets both, as clients did before the capability existed"
        );
        assert_eq!(
            declined_calls,
            (false, false),
            "a client that says it does not display them pays for neither"
        );
        assert_eq!(
            post_turn_calls(&requests, &declined),
            (true, true),
            "the same session gets both once a client that displays them loads it"
        );
        assert_eq!(
            post_turn_calls(&requests, &switched_off),
            (false, false),
            "an explicit off wins over the declaration"
        );
    });
}
