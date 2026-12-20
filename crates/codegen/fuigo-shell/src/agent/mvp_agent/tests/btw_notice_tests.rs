//! `fuigo/btw` through its real handler: the image-omitted notice reaches the session actor once, with the total count.

use agent_client_protocol as acp;

use super::{build_minimal_agent_for_tests, make_test_handle};
use crate::extensions::btw::{handle_btw, side_question_omit_notice};
use crate::session::SessionCommand;

/// Removing the `add_omit_notice` call in `handle_btw` leaves the client's own notice (2 images) unchanged and this fails.
#[tokio::test]
async fn handle_btw_folds_the_omit_notice_into_one_total() {
    let agent = build_minimal_agent_for_tests();
    let sid = acp::SessionId::new("btw-notice");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut handle = make_test_handle("test-model", false, None);
    handle.cmd_tx = tx;
    agent.insert_resident(&sid, handle);

    // Over the 50MB cap by itself, so the shell drops it and counts one omission
    let too_big = acp::ImageContent::new("A".repeat(66_700_000), "image/png");
    let text = format!("what\n\n{}", side_question_omit_notice(2));
    let params = serde_json::json!({
        "sessionId": "btw-notice",
        "question": "what",
        "content": [
            acp::ContentBlock::Text(acp::TextContent::new(text)),
            acp::ContentBlock::Image(too_big),
        ],
    });
    let raw = serde_json::value::to_raw_value(&params).unwrap();
    drop(params);
    let args = acp::ExtRequest::new("fuigo/btw", std::sync::Arc::from(raw));

    let (result, seen) = tokio::join!(handle_btw(&agent, &args), async {
        match rx.recv().await.expect("the question reaches the session") {
            SessionCommand::SideQuestion {
                question,
                images,
                respond_to,
            } => {
                let _ = respond_to.send(Ok("answer".to_string()));
                (question, images.len())
            }
            _ => panic!("expected a side question"),
        }
    });
    result.expect("btw answers");
    assert_eq!(seen.1, 0, "the oversized image is not forwarded");
    assert_eq!(seen.0, format!("what\n\n{}", side_question_omit_notice(3)));
}
