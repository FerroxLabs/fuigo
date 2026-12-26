use super::{fingerprint_prefix, prefire_lead_percent};
use fuigo_sampling_types::ConversationItem;

#[test]
fn fingerprint_stable_for_same_prefix() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi"),
    ];
    assert_eq!(fingerprint_prefix(&items), fingerprint_prefix(&items));
}

#[test]
fn fingerprint_changes_when_prefix_content_changes() {
    let base = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ];
    let edited = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("HELLO there"), // The changed text stands in for a real edit or rewind of the prefix
    ];
    assert_ne!(
        fingerprint_prefix(&base),
        fingerprint_prefix(&edited),
        "a changed prefix must invalidate the cached NOTE1 fingerprint"
    );
}

#[test]
fn fingerprint_changes_with_length() {
    let short = vec![ConversationItem::user("a")];
    let long = vec![
        ConversationItem::user("a"),
        ConversationItem::assistant("b"),
    ];
    assert_ne!(fingerprint_prefix(&short), fingerprint_prefix(&long));
}

#[test]
fn fingerprint_changes_when_tool_calls_or_images_change() {
    use fuigo_sampling_types::conversation::{ContentPart, ToolCall};
    let call = |args: &str| {
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            id: "c1".into(),
            name: "edit".into(),
            arguments: args.into(),
        }])
    };
    let image = |url: &str| ContentPart::Image { url: url.into() };
    let with = |args: &str, user_image: &str, result_image: &str| {
        vec![
            ConversationItem::user_with_parts(vec![image(user_image)]),
            call(args),
            ConversationItem::tool_result_with_images("c1", "ok", vec![image(result_image)]),
        ]
    };
    let base = fingerprint_prefix(&with("a", "u1", "r1"));
    assert_eq!(base, fingerprint_prefix(&with("a", "u1", "r1")));
    assert_ne!(
        base,
        fingerprint_prefix(&with("b", "u1", "r1")),
        "tool-call arguments"
    );
    assert_ne!(
        base,
        fingerprint_prefix(&with("a", "u2", "r1")),
        "a user image"
    );
    assert_ne!(
        base,
        fingerprint_prefix(&with("a", "u1", "r2")),
        "a tool-result image"
    );
}

#[test]
fn prefire_lead_percent_defaults_to_10() {
    // SAFETY: single-threaded test mutation of our own env var.
    unsafe { std::env::remove_var("FUIGO_PREFIRE_LEAD_PERCENT") };
    assert_eq!(prefire_lead_percent(), 10);
}

#[tokio::test]
async fn prefire_start_is_never_below_three_quarters_of_threshold() {
    use crate::session::acp_session::support::create_test_actor;
    use tokio::sync::mpsc;

    tokio::task::LocalSet::new()
        .run_until(async {
            for (threshold, start) in [(85, 75_000), (20, 15_000)] {
                for used in [start - 1, start] {
                    let actor = create_test_actor(
                        used,
                        100_000,
                        threshold,
                        mpsc::unbounded_channel().0,
                        mpsc::unbounded_channel().0,
                    )
                    .await;
                    assert_eq!(
                        actor.should_prefire_two_pass().await,
                        used == start,
                        "{threshold}% at {used}"
                    );
                }
            }
        })
        .await;
}
