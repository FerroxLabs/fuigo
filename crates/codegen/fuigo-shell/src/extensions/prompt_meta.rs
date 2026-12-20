use agent_client_protocol::{ContentBlock, Meta, TextContent};
use serde::{Deserialize, Serialize};

const SEND_AS_TEXT: &str = "sendAsText";
/// Marks text the pager took from speech; only it skips file mentions and image recovery.
const DICTATED: &str = "dictated";

/// Text and its slash-resolution intent travel together until serialized as ACP content.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptText {
    pub text: String,
    send_as_text: bool,
    dictated: bool,
}

impl From<String> for PromptText {
    fn from(text: String) -> Self {
        Self {
            text,
            send_as_text: false,
            dictated: false,
        }
    }
}

impl From<&str> for PromptText {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl PromptText {
    pub fn literal(text: String) -> Self {
        Self {
            text,
            send_as_text: true,
            dictated: false,
        }
    }

    /// A transcript: literal text that also never names files to read.
    pub fn dictated(text: String) -> Self {
        Self {
            text,
            send_as_text: true,
            dictated: true,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn is_literal(&self) -> bool {
        self.send_as_text
    }

    pub fn is_dictated(&self) -> bool {
        self.dictated
    }

    pub fn from_blocks(text: String, blocks: &[ContentBlock]) -> Self {
        Self {
            text,
            send_as_text: send_as_text(blocks),
            dictated: dictated(blocks),
        }
    }

    pub fn edited(self, text: String) -> Self {
        if self.text == text { self } else { text.into() }
    }

    pub fn into_block(self, meta: Option<Meta>) -> ContentBlock {
        let marks = Self {
            text: String::new(),
            ..self
        };
        let mut block = ContentBlock::Text(TextContent::new(self.text).meta(meta));
        marks.stamp(std::slice::from_mut(&mut block));
        block
    }

    /// Retain the intent when the attachment pipeline rewrites the text block.
    pub fn stamp(&self, blocks: &mut [ContentBlock]) {
        if self.send_as_text {
            stamp_flag(blocks, SEND_AS_TEXT);
        }
        if self.dictated {
            stamp_flag(blocks, DICTATED);
        }
    }
}

fn stamp_flag(blocks: &mut [ContentBlock], key: &str) {
    if let Some(text) = blocks.iter_mut().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text),
        _ => None,
    }) {
        text.meta
            .get_or_insert_with(Meta::new)
            .insert(key.into(), serde_json::Value::Bool(true));
    }
}

fn flag(blocks: &[ContentBlock], key: &str) -> bool {
    blocks
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text(text) => Some(text),
            _ => None,
        })
        .and_then(|text| text.meta.as_ref()?.get(key)?.as_bool())
        .unwrap_or(false)
}

pub fn send_as_text(blocks: &[ContentBlock]) -> bool {
    flag(blocks, SEND_AS_TEXT)
}

/// Whether the prompt is a pager transcript (implies [`send_as_text`]).
pub fn dictated(blocks: &[ContentBlock]) -> bool {
    send_as_text(blocks) && flag(blocks, DICTATED)
}

/// Typed metadata for a prompt `TextContent._meta` field.
/// Use this instead of ad-hoc `serde_json::json!()` on the sender side and manual `.get()` parsing on the receiver side.
/// Wire-compatible with the existing format: `{"bash_command": "ls -la"}`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptBlockMeta {
    /// Direct bash command to execute (bypasses agent loop).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_command: Option<String>,
}

impl PromptBlockMeta {
    /// Create meta for a direct bash command.
    pub fn bash(command: impl Into<String>) -> Self {
        Self {
            bash_command: Some(command.into()),
        }
    }

    /// Try to parse from a freeform `_meta` map.
    pub fn from_value(value: &agent_client_protocol::Meta) -> Option<Self> {
        serde_json::from_value(serde_json::Value::Object(value.clone())).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r412_only_a_transcript_carries_the_dictated_mark() {
        for (prompt, literal, dictated) in [
            (PromptText::from("typed"), false, false),
            (PromptText::literal("typed".into()), true, false),
            (PromptText::dictated("spoken".into()), true, true),
        ] {
            let blocks = [prompt.clone().into_block(None)];
            assert_eq!(send_as_text(&blocks), literal);
            assert_eq!(super::dictated(&blocks), dictated);
            assert_eq!(
                PromptText::from_blocks(prompt.text.clone(), &blocks),
                prompt
            );
        }
    }

    #[test]
    fn bash_roundtrip_serde() {
        let meta = PromptBlockMeta::bash("ls -la");
        let json = serde_json::to_value(&meta).unwrap();
        let parsed: PromptBlockMeta = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.bash_command, Some("ls -la".to_string()));
    }

    #[test]
    fn from_value_legacy_compat() {
        let val = serde_json::json!({"bash_command": "ls"});
        let meta = PromptBlockMeta::from_value(val.as_object().unwrap()).unwrap();
        assert_eq!(meta.bash_command, Some("ls".to_string()));
    }

    #[test]
    fn from_value_unrelated_meta() {
        let val = serde_json::json!({"other": 1});
        let meta = PromptBlockMeta::from_value(val.as_object().unwrap());
        assert!(meta.is_some());
        assert_eq!(meta.unwrap().bash_command, None);
    }

    #[test]
    fn from_value_empty_object() {
        let val = serde_json::json!({});
        let meta = PromptBlockMeta::from_value(val.as_object().unwrap());
        assert!(meta.is_some());
        assert_eq!(meta.unwrap().bash_command, None);
    }

    #[test]
    fn skip_serializing_none() {
        let meta = PromptBlockMeta { bash_command: None };
        let json = serde_json::to_value(&meta).unwrap();
        assert!(!json.as_object().unwrap().contains_key("bash_command"));
    }
}
