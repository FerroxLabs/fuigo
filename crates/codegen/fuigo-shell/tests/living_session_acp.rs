//! What changes around an open session must reach it: a tool server added after a start without any, a replaced API
//! key, and the note about older images that are no longer sent.
#![cfg(unix)]

#[allow(dead_code)]
mod acp_harness;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use acp_harness::{
    RPC_TIMEOUT, connect_and_auth, ext_method, new_session, prompt_turn, run_agent_test,
};
use agent_client_protocol::{self as acp, Agent as _};
use base64::Engine as _;
use fuigo_test_support::MockInferenceServer;
use serde_json::{Value, json};

const NEW_KEY: &str = "replaced-key-FAKE";

/// Answers `initialize` and `tools/list` (one tool), and acknowledges any other request.
const SERVER: &str = r#"import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    if m["method"] == "initialize":
        r = {"protocolVersion": m["params"]["protocolVersion"], "capabilities": {"tools": {}},
             "serverInfo": {"name": "late", "version": "0"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": "ping", "description": "Ping", "inputSchema": {"type": "object"}}]}
    else:
        r = {}
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#;

/// Collects the notes of every `image_dropped`.
struct Client(Rc<RefCell<Vec<String>>>);

#[async_trait::async_trait(?Send)]
impl acp::Client for Client {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        Ok(acp::RequestPermissionResponse::new(
            acp_harness::allow_once(&args),
        ))
    }
    async fn session_notification(&self, _: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        if let Ok(value) = serde_json::from_str::<Value>(args.params.get())
            && value["update"]["sessionUpdate"] == "image_dropped"
        {
            self.0
                .borrow_mut()
                .push(value["update"]["notes"].to_string());
        }
        Ok(())
    }
}

/// The last foreground request: `(authorization, body)`.
fn last_request(mock: &MockInferenceServer) -> (String, Value) {
    let entry = mock
        .requests()
        .into_iter()
        .rfind(|r| {
            r.path == "/v1/chat/completions"
                && r.body.as_ref().is_some_and(|b| !b["tools"].is_null())
        })
        .expect("a request with tools");
    (
        entry.authorization.unwrap_or_default(),
        entry.body.unwrap_or_default(),
    )
}

fn offers_tool_search(mock: &MockInferenceServer) -> bool {
    let tools = last_request(mock).1["tools"].to_string();
    assert_eq!(
        tools.contains("\"search_tool\""),
        tools.contains("\"use_tool\""),
        "the two tools come and go together"
    );
    tools.contains("\"search_tool\"")
}

fn png(shade: u8) -> String {
    let img = image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([x as u8, y as u8, shade]));
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png)
        .expect("encode fixture png");
    base64::engine::general_purpose::STANDARD.encode(png.into_inner())
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[test]
fn an_open_session_follows_a_late_tool_server_a_new_key_and_the_image_limit() {
    run_agent_test(|cwd, mock| async move {
        // SAFETY: the only other live threads are the mock's HTTP workers, which never read env.
        unsafe { std::env::set_var("FUIGO_MAX_REQUEST_IMAGES", "2") };
        let notes = Rc::new(RefCell::new(Vec::new()));
        let (conn, _) = connect_and_auth(Client(notes.clone()), "living-session").await;
        let session = new_session(&conn, &cwd).await;

        prompt_turn(&conn, &session, "one").await;
        assert!(
            !offers_tool_search(&mock),
            "no server, so no tools that only reach servers"
        );

        // A server is declared and switched on while the session is open.
        let fuigo_home = std::path::PathBuf::from(std::env::var("FUIGO_HOME").expect("FUIGO_HOME"));
        let script = fuigo_home.join("late.py");
        std::fs::write(&script, SERVER).expect("server script");
        std::fs::write(
            fuigo_home.join("config.toml"),
            format!(
                "[mcp_servers.late]\ncommand = \"python3\"\nargs = [\"{}\"]\nstartup_timeout_sec = 10\n",
                script.display()
            ),
        )
        .expect("config.toml");
        ext_method(
            &conn,
            "fuigo/mcp/toggle",
            json!({ "session_id": session.0.as_ref(), "server_name": "late", "enabled": true }),
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            prompt_turn(&conn, &session, "two").await;
            if offers_tool_search(&mock) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "a server added to an open session must be reachable from it"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // The client signs in again with another key; the open session must stop sending the old one.
        assert!(!last_request(&mock).0.contains(NEW_KEY));
        tokio::time::timeout(
            RPC_TIMEOUT,
            conn.authenticate(
                acp::AuthenticateRequest::new(acp::AuthMethodId::new("fuigo.api_key")).meta(
                    json!({ "headless": true, "fuigo/apiKey": { "key": NEW_KEY } })
                        .as_object()
                        .cloned(),
                ),
            ),
        )
        .await
        .expect("authenticate timed out")
        .expect("authenticate failed");
        prompt_turn(&conn, &session, "three").await;
        assert_eq!(last_request(&mock).0, format!("Bearer {NEW_KEY}"));

        // One image per turn with a limit of two: the third and fourth turn each leave one more out, and say so once.
        let mut sent = Vec::new();
        for shade in 0..4 {
            tokio::time::timeout(
                RPC_TIMEOUT,
                conn.prompt(acp::PromptRequest::new(
                    session.clone(),
                    vec![
                        acp::ContentBlock::Text(acp::TextContent::new("look")),
                        acp::ContentBlock::Image(acp::ImageContent::new(png(shade), "image/png")),
                    ],
                )),
            )
            .await
            .expect("prompt timed out")
            .expect("prompt failed");
            sent.push(
                last_request(&mock).1["messages"]
                    .to_string()
                    .matches("data:image/")
                    .count(),
            );
        }
        prompt_turn(&conn, &session, "no new image").await;
        assert_eq!(sent, [1, 2, 2, 2]);
        let notes = notes.borrow();
        assert_eq!(
            notes.len(),
            2,
            "one note per rise, none for a repeat: {notes:?}"
        );
        assert!(
            notes[0].contains("1 older image(s) are no longer sent"),
            "{notes:?}"
        );
    });
}
