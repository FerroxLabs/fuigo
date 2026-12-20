use fuigo_sampling_types::conversation::{
    ConversationItem, ConversationRequest, build_messages_request,
};
use fuigo_sampling_types::{ApiBackend, PromptCacheTtl, rs};

fn request(ttl: Option<PromptCacheTtl>) -> ConversationRequest {
    ConversationRequest {
        items: vec![
            ConversationItem::system("s"),
            ConversationItem::user("one"),
            ConversationItem::assistant("two"),
            ConversationItem::user("three"),
        ],
        prompt_cache_ttl: ttl,
        ..Default::default()
    }
}

fn wires(ttl: Option<PromptCacheTtl>) -> (String, String) {
    let request = request(ttl);
    (
        serde_json::to_string(&build_messages_request(&request)).unwrap(),
        serde_json::to_string(&rs::CreateResponse::from(&request)).unwrap(),
    )
}

#[test]
fn unset_keeps_the_wire_as_it_was() {
    let (messages, responses) = wires(None);
    // The exact mark sent before the field existed, on all three breakpoints.
    assert_eq!(
        messages
            .matches(r#""cache_control":{"type":"ephemeral"}"#)
            .count(),
        3
    );
    assert!(!messages.contains("ttl"));
    assert!(!responses.contains("prompt_cache_retention"));
}

#[test]
fn each_value_reaches_only_its_own_backend() {
    let (plain_messages, plain_responses) = wires(None);
    for (ttl, text) in [(PromptCacheTtl::M5, "5m"), (PromptCacheTtl::H1, "1h")] {
        let (messages, responses) = wires(Some(ttl));
        let mark = format!(r#""cache_control":{{"type":"ephemeral","ttl":"{text}"}}"#);
        assert_eq!(messages.matches(&mark).count(), 3, "{messages}");
        assert_eq!(responses, plain_responses);
        assert!(ttl.unsupported_reason(&ApiBackend::Messages).is_none());
        assert!(
            ttl.unsupported_reason(&ApiBackend::Responses)
                .unwrap()
                .contains("24h")
        );
    }
    for (ttl, text) in [
        (PromptCacheTtl::InMemory, "in_memory"),
        (PromptCacheTtl::H24, "24h"),
    ] {
        let (messages, responses) = wires(Some(ttl));
        assert!(responses.contains(&format!(r#""prompt_cache_retention":"{text}""#)));
        assert_eq!(messages, plain_messages);
        assert!(ttl.unsupported_reason(&ApiBackend::Responses).is_none());
        assert!(
            ttl.unsupported_reason(&ApiBackend::Messages)
                .unwrap()
                .contains("1h")
        );
    }
    assert!(
        PromptCacheTtl::H1
            .unsupported_reason(&ApiBackend::ChatCompletions)
            .is_some()
    );
}
