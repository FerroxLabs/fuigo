//! `fuigo/interject` extension handler.
//!
//! Queues a mid-turn interjection into the active session's pending interjection buffer.
//! The session actor drains it at the next safe point in `process_conversation_turn`.

use agent_client_protocol as acp;

use super::{ExtResult, parse_params};
use crate::agent::MvpAgent;
use crate::session::SessionCommand;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InterjectRequest {
    session_id: String,
    text: String,
    #[serde(default)]
    interjection_id: Option<String>,
    /// Optional structured blocks (text and images) from image-capable clients.
    /// Absent means the legacy text-only wire shape (empty after default).
    #[serde(default)]
    content: Vec<acp::ContentBlock>,
}

/// Handle `fuigo/interject`: queue a mid-turn user interjection.
pub async fn handle(agent: &MvpAgent, args: &acp::ExtRequest) -> ExtResult {
    let req: InterjectRequest = parse_params(args)?;
    let sid: acp::SessionId = req.session_id.clone().into();
    // An interjection racing a reconnect-replayed `session/load` (leader restart) waits for the load instead of failing
    let session_handle = agent.session_handle_waiting_for_load(&sid).await;
    let Some(session) = session_handle else {
        return Err(crate::acp_error::invalid_params(format!(
            "session not found: {}",
            req.session_id
        )));
    };

    // With no turn running it starts one of its own, which waits for the session's model as a prompt does.
    if agent.stands_in(&sid) {
        agent.side_call_pick_settled(&sid).await?;
    }

    let mut text = super::prompt_meta::PromptText::from_blocks(req.text, &req.content);
    let (text_override, images) = super::content::split_content(req.content);
    if let Some(text_override) = text_override {
        text.text = text_override;
    }
    let _ = session.cmd_tx.send(SessionCommand::Interject {
        text,
        id: req.interjection_id,
        images,
    });

    super::to_ext_response(Ok(serde_json::json!({
        "status": "queued",
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Legacy wire shape (no `content`) parses byte-identically: text-only, zero images, no text override.
    #[test]
    fn parse_without_content_is_legacy_text_only() {
        let req: InterjectRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "text": "steer left",
            "interjectionId": "i1",
        }))
        .expect("legacy params must parse");
        assert_eq!(req.text, "steer left");
        assert_eq!(req.interjection_id.as_deref(), Some("i1"));
        let (text_override, images) = crate::extensions::content::split_content(req.content);
        assert_eq!(text_override, None);
        assert!(images.is_empty());
    }

    /// `content` with text and image blocks parses; the images are extracted.
    /// The Text block (the client's rewritten, path-stripped text) overrides the raw `text` param.
    #[test]
    fn parse_with_content_extracts_images_and_prefers_block_text() {
        let req: InterjectRequest = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "text": "look at [Image #1: /tmp/x.png]",
            "content": [
                { "type": "text", "text": "look at [Image #1]" },
                { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
            ],
        }))
        .expect("content params must parse");
        let (text_override, images) = crate::extensions::content::split_content(req.content);
        assert_eq!(
            text_override.as_deref(),
            Some("look at [Image #1]"),
            "rewritten block text must win over the raw text param"
        );
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].data, "aGVsbG8=");
    }

    /// Garbage `content` fails the whole parse (strict, like other params) instead of silently dropping attachments.
    #[test]
    fn parse_with_garbage_content_is_an_error() {
        let result: Result<InterjectRequest, _> = serde_json::from_value(serde_json::json!({
            "sessionId": "s1",
            "text": "steer",
            "content": "not an array",
        }));
        assert!(result.is_err(), "garbage content must be rejected");
    }
}
