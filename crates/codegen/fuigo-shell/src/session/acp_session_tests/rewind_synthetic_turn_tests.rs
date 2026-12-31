//! Regression tests: rewind must remove the rewound turn even when the session contains synthetic-origin turns.
//! Synthetic origins include auto-wake task/subagent completions, notification drains, and scheduler fires.
//!
//! Those turns increment `prompt_index` but push a *synthetic* `User` item.
//! Truncation that counts only non-synthetic `User` items therefore leaves the "rewound" turn in the model's context.

use super::support::{create_test_actor, drain_gateway, give_test_writer};
use super::{PromptMode, SessionActor};

use crate::sampling::ConversationItem;
use crate::session::{RewindMode, RewindRequest};

#[tokio::test(flavor = "current_thread")]
async fn live_prompt_echo_keeps_submitted_blocks_and_saved_pictures_keep_their_slots() {
    use super::support::spawn_capturing_gateway_loop;
    use crate::session::{persistence::PersistenceMsg, storage::SessionUpdate};
    use agent_client_protocol as acp;
    use base64::Engine as _;

    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (live, _) = spawn_capturing_gateway_loop(gateway_rx);
            let gateway = fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx.clone());
            let (persistence_tx, mut persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            let actor = std::sync::Arc::new(
                create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await,
            );
            let pixels = image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]));
            let mut gif = std::io::Cursor::new(Vec::new());
            pixels.write_to(&mut gif, image::ImageFormat::Gif).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("first.gif");
            std::fs::write(&path, gif.get_ref()).unwrap();
            let uri = url::Url::from_file_path(path).unwrap().to_string();
            let image = acp::ImageContent::new(
                base64::engine::general_purpose::STANDARD.encode(gif.into_inner()),
                "image/gif",
            );
            let blocks = vec![
                acp::ContentBlock::Image(image.clone().uri(uri.clone())),
                acp::ContentBlock::Text(acp::TextContent::new("Between pictures")),
                acp::ContentBlock::Image(acp::ImageContent::new("invalid", "image/png")),
                acp::ContentBlock::Image(image),
            ];
            let expected: Vec<_> = blocks
                .iter()
                .map(|block| serde_json::to_value(block).unwrap())
                .collect();
            let (parsed, ready) = tokio::sync::oneshot::channel();
            let mut turn = std::pin::pin!(actor.handle_prompt(
                "pictures",
                blocks,
                PromptMode::Agent,
                None,
                None,
                None,
                None,
                true,
                false,
                None,
                None,
                Some(parsed),
            ));
            tokio::select! {
                biased;
                result = ready => {
                    result.expect("prompt was parsed");
                }
                result = &mut turn => panic!("turn ended before it was parsed: {result:?}"),
            }
            gateway
                .forward_with_completion(acp::SessionNotification::new(
                    actor.session_info.id.clone(),
                    acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(
                        Vec::new(),
                    )),
                ))
                .await
                .unwrap()
                .unwrap();
            let live_blocks: Vec<_> = live
                .lock()
                .unwrap()
                .iter()
                .map(|frame| &frame["update"])
                .filter(|update| update["sessionUpdate"] == "user_message_chunk")
                .map(|update| update["content"].clone())
                .collect();
            assert_eq!(live_blocks, expected);

            let saved: Vec<_> = std::iter::from_fn(|| persistence_rx.try_recv().ok())
                .filter_map(|msg| match msg {
                    PersistenceMsg::Update(SessionUpdate::Acp(n)) => match n.update {
                        acp::SessionUpdate::UserMessageChunk(chunk) => Some(chunk.content),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            use acp::ContentBlock::{Image, Text};
            let [Image(first), Text(text), Image(last)] = saved.as_slice() else {
                panic!("expected the two saved pictures around the text: {saved:?}");
            };
            assert_eq!(text.text, "Between pictures");
            assert_eq!(first.uri.as_deref(), Some(uri.as_str()));
            assert!(last.uri.is_none());
            assert_eq!(first.mime_type, "image/png");
            assert_eq!(last.mime_type, "image/png");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn image_only_prompt_keeps_the_same_rewind_points_after_reload() {
    use crate::session::persistence::{default_model_id, session_dir, test_seam};
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use agent_client_protocol as acp;
    use base64::Engine as _;

    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            drain_gateway(gateway_rx);
            let permission_gateway = fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx.clone());
            let (persistence_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let mut actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;
            let dir = session_dir(&actor.session_info);
            let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
            storage
                .init_session(&actor.session_info, default_model_id())
                .await
                .unwrap();
            actor.notifications.persistence_tx =
                test_seam::spawn_actor(actor.session_info.clone(), std::sync::Arc::new(storage));
            give_test_writer(&mut actor);
            use fuigo_workspace::permission::rules::parse_permission_rule;
            use fuigo_workspace::permission::types::{PermissionConfig, RuleAction};

            let denied = actor.tool_context.cwd.join("blocked.png");
            actor.permissions = fuigo_workspace::permission::spawn_permission_manager(
                actor.session_info.id.clone(),
                permission_gateway,
                actor.tool_context.cwd.clone(),
                fuigo_workspace::permission::ClientType::Generic,
                Some(PermissionConfig::new(vec![
                    parse_permission_rule("Read(blocked.png)", RuleAction::Deny).unwrap(),
                ])),
                vec![],
                vec![],
                false,
                None,
            )
            .0;
            let actor = std::sync::Arc::new(actor);

            let pixels = image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 2, 3, 255]));
            let mut gif = std::io::Cursor::new(Vec::new());
            pixels.write_to(&mut gif, image::ImageFormat::Gif).unwrap();
            let gif_path = dir.join("allowed.gif");
            std::fs::write(&gif_path, gif.get_ref()).unwrap();
            let image = acp::ImageContent::new(
                base64::engine::general_purpose::STANDARD.encode(gif.into_inner()),
                "image/gif",
            )
            .uri(url::Url::from_file_path(gif_path).unwrap().to_string());
            let mut png = std::io::Cursor::new(Vec::new());
            pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let blocked = acp::ImageContent::new(
                base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                "image/png",
            )
            .meta(Some(
                fuigo_shared::placeholder_images::display_number_meta_with_source(
                    2,
                    Some(denied.as_ref()),
                ),
            ));
            for (id, blocks) in [
                (
                    "picture",
                    vec![
                        acp::ContentBlock::Image(image),
                        acp::ContentBlock::Image(blocked),
                    ],
                ),
                (
                    "follow-up",
                    vec![acp::ContentBlock::Text(acp::TextContent::new("Follow-up"))],
                ),
            ] {
                let (ack, committed) = tokio::sync::oneshot::channel();
                let mut turn = Box::pin(actor.handle_prompt(
                    id,
                    blocks,
                    PromptMode::Agent,
                    None,
                    None,
                    None,
                    None,
                    true,
                    false,
                    None,
                    Some(ack),
                    None,
                ));
                tokio::select! {
                    biased;
                    result = committed => result.expect("prompt was committed"),
                    result = &mut turn => panic!("turn ended before it committed: {result:?}"),
                }
            }

            use crate::extensions::notification::{
                CompactionCheckpointFile, CompactionCheckpointInfo, SessionNotification,
                SessionUpdate as FuigoUpdate,
            };
            use crate::sampling::ContentPart;
            use crate::session::persistence::PersistenceMsg;
            use crate::session::storage::SessionUpdate;

            let images = |items: &[ConversationItem]| {
                items
                    .iter()
                    .flat_map(|item| match item {
                        ConversationItem::User(user) => user.content.as_slice(),
                        _ => &[],
                    })
                    .filter_map(|part| match part {
                        ContentPart::Image { url } => Some(url.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let sent = images(&actor.chat_state_handle.get_conversation().await);
            assert!(matches!(sent.as_slice(), [url] if url.starts_with("data:image/png;base64,")));
            let checkpoint = CompactionCheckpointFile {
                inherited_prefix_len: None,
                checkpoint_id: "checkpoint".into(),
                prompt_index_at_compaction: 2,
                compacted_history: vec![ConversationItem::user_meta("Summary")],
                schema_version: 1,
                created_at: chrono::Utc::now().to_rfc3339(),
                original_user_info: None,
                original_head_withheld: false,
                reread_file_paths: vec![],
            };
            let info = CompactionCheckpointInfo {
                checkpoint_id: checkpoint.checkpoint_id.clone(),
                prompt_index_at_compaction: checkpoint.prompt_index_at_compaction,
                checkpoint_file: "compaction_checkpoints/checkpoint.json".into(),
                auto_continue: None,
                schema_version: checkpoint.schema_version,
                created_at: checkpoint.created_at.clone(),
            };
            let persist = &actor.notifications.persistence_tx;
            persist
                .send(PersistenceMsg::CompactionCheckpoint(checkpoint))
                .unwrap();
            persist
                .send(PersistenceMsg::Update(SessionUpdate::Fuigo(Box::new(
                    SessionNotification {
                        session_id: actor.session_info.id.clone(),
                        update: FuigoUpdate::CompactionCheckpoint(Box::new(info)),
                        meta: None,
                    },
                ))))
                .unwrap();
            let (respond_to, flushed) = tokio::sync::oneshot::channel();
            persist
                .send(PersistenceMsg::FlushAndAck { respond_to })
                .unwrap();
            flushed.await.unwrap().unwrap();
            let replayed = crate::session::helpers::replay::replay_to_prompt(
                &dir.join("updates.jsonl"),
                &dir,
                1,
            )
            .unwrap();
            assert_eq!(images(&replayed.conversation), sent);

            let live = actor.get_rewind_points().await.rewind_points;
            let saved =
                SessionActor::load_user_prompts_from_updates(&dir.join("updates.jsonl")).unwrap();
            assert_eq!(saved, ["", "Follow-up"]);
            let mut reopened = actor.chat_state_handle.snapshot().await.unwrap();
            reopened.prompt_index = saved.len();
            reopened.prompt_texts = saved;
            actor.chat_state_handle.restore_snapshot(reopened);
            let restored = actor.get_rewind_points().await.rewind_points;
            let previews = |points: Vec<crate::session::acp_types::RewindPointInfo>| {
                points
                    .into_iter()
                    .map(|point| (point.prompt_index, point.prompt_preview))
                    .collect::<Vec<_>>()
            };
            assert_eq!(previews(live), previews(restored));
        })
        .await;
}

/// Build the canonical session shape that triggered the bug:
///
/// ```text
/// [Sys, User(user_info), U0(real), A0, U1(auto-wake, synthetic), A1, U2(real), A2]
/// prompt_index = 3, prompt_texts = [P0, TASK_WAKE, P2]
/// ```
///
/// Turn 1 is a background-task auto-wake (`PromptOrigin::TaskCompleted`): it consumed a prompt index but its user item is synthetic.
fn seed_conversation(mark_turn_starts: bool) -> Vec<ConversationItem> {
    let turn_user = |text: &str, idx: usize| {
        let mut item = ConversationItem::user(text);
        if mark_turn_starts {
            item.set_prompt_index(idx);
        }
        item
    };
    let auto_wake = |text: &str, idx: usize| {
        let mut item = ConversationItem::task_completed(text);
        if mark_turn_starts {
            item.set_prompt_index(idx);
        }
        item
    };
    vec![
        ConversationItem::system("SYS"),
        ConversationItem::user("<user_info>OS: test</user_info>"),
        turn_user("P0", 0),
        ConversationItem::assistant("A0"),
        auto_wake("Background task abc completed", 1),
        ConversationItem::assistant("A1"),
        turn_user("P2", 2),
        ConversationItem::assistant("A2"),
    ]
}

async fn run_rewind_over_synthetic_turn(mark_turn_starts: bool) {
    let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
    let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

    let mut snap = actor
        .chat_state_handle
        .snapshot()
        .await
        .expect("snapshot available");
    snap.conversation = seed_conversation(mark_turn_starts);
    snap.prompt_index = 3;
    snap.prompt_texts = vec![
        "P0".into(),
        "Background task abc completed".into(),
        "P2".into(),
    ];
    snap.last_compaction_prompt_index = None;
    actor.chat_state_handle.restore_snapshot(snap);

    // Rewind to prompt #2: "restore state before P2 ran"
    let resp = actor
        .handle_rewind(RewindRequest {
            approved_conflicts: None,
            keep_conflicts: vec![],
            target_prompt_index: 2,
            force: true,
            mode: RewindMode::ConversationOnly,
        })
        .await
        .expect("handle_rewind ok");
    assert!(resp.success, "rewind should succeed: {resp:?}");
    assert_eq!(resp.prompt_text.as_deref(), Some("P2"));

    let conv = actor.chat_state_handle.get_conversation().await;
    let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();

    assert!(
        !texts.iter().any(|t| t == "P2" || t == "A2"),
        "rewound turn must not stay in the model's context \
         (mark_turn_starts={mark_turn_starts}): {texts:?}"
    );
    assert_eq!(
        texts,
        vec![
            "SYS",
            "<user_info>OS: test</user_info>",
            "P0",
            "A0",
            "Background task abc completed",
            "A1",
        ],
        "conversation must keep prompts 0..=1 only"
    );
    assert_eq!(actor.chat_state_handle.get_prompt_index().await, 2);
}

/// Marker-less items come from sessions persisted before `UserItem.prompt_index` existed.
/// The counting fallback must classify the synthetic auto-wake item as a turn start.
#[tokio::test(flavor = "current_thread")]
async fn rewind_removes_turn_after_synthetic_auto_wake_unmarked() {
    let local = tokio::task::LocalSet::new();
    local.run_until(run_rewind_over_synthetic_turn(false)).await;
}

/// Marked items (what `turn.rs` stamps on every turn start): the explicit per-item prompt index takes priority.
#[tokio::test(flavor = "current_thread")]
async fn rewind_removes_turn_after_synthetic_auto_wake_marked() {
    let local = tokio::task::LocalSet::new();
    local.run_until(run_rewind_over_synthetic_turn(true)).await;
}

/// Rewind on a session with no prompts: the picker has nothing to offer and an execute request is rejected (no silent no-op "success").
#[tokio::test(flavor = "current_thread")]
async fn rewind_with_no_prompts_lists_no_points_and_rejects_execute() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
            let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

            let points = actor.get_rewind_points().await;
            assert!(
                points.rewind_points.is_empty(),
                "fresh session must expose zero rewind points: {points:?}"
            );

            let resp = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 0,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(!resp.success, "rewind with no prompts must be rejected");
            assert!(
                resp.error
                    .as_deref()
                    .unwrap_or("")
                    .contains("Cannot rewind"),
                "rejection must carry a clear error: {resp:?}"
            );
        })
        .await;
}

/// Rewind to the conversation start (target = 0) keeps only the session preamble, even when turn 0 exists alongside synthetic auto-wake turns.
/// The preamble is the System item, the user_info item, and any pre-turn synthetic reminders.
#[tokio::test(flavor = "current_thread")]
async fn rewind_to_start_keeps_only_preamble() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
            let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

            let mut conversation = seed_conversation(true);
            // Pre-turn reminder in the preamble prefix must survive target=0.
            conversation.insert(2, ConversationItem::system_reminder("skills"));
            let mut snap = actor
                .chat_state_handle
                .snapshot()
                .await
                .expect("snapshot available");
            snap.conversation = conversation;
            snap.prompt_index = 3;
            snap.prompt_texts = vec![
                "P0".into(),
                "Background task abc completed".into(),
                "P2".into(),
            ];
            actor.chat_state_handle.restore_snapshot(snap);

            let resp = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 0,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(resp.success, "rewind to start should succeed: {resp:?}");
            assert_eq!(resp.prompt_text.as_deref(), Some("P0"));

            let conv = actor.chat_state_handle.get_conversation().await;
            let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();
            assert_eq!(
                texts,
                vec!["SYS", "<user_info>OS: test</user_info>", "skills"],
                "target 0 must keep only the preamble prefix"
            );
            assert_eq!(actor.chat_state_handle.get_prompt_index().await, 0);

            // With prompt_index back at 0 the session behaves like a fresh one: no points, further rewinds rejected
            assert!(actor.get_rewind_points().await.rewind_points.is_empty());
            let again = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 0,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(!again.success, "no prompts left to rewind: {again:?}");
        })
        .await;
}

/// Two sequential rewinds narrow the history correctly each time.
/// The second rewind operates on the already-truncated conversation, with markers still present on the surviving items.
#[tokio::test(flavor = "current_thread")]
async fn rewind_twice_narrows_history_each_time() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
            let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

            // 5 turns: real, wake, real, wake, real.
            let marked = |text: &str, idx: usize| {
                let mut item = ConversationItem::user(text);
                item.set_prompt_index(idx);
                item
            };
            let marked_wake = |text: &str, idx: usize| {
                let mut item = ConversationItem::task_completed(text);
                item.set_prompt_index(idx);
                item
            };
            let mut snap = actor
                .chat_state_handle
                .snapshot()
                .await
                .expect("snapshot available");
            snap.conversation = vec![
                ConversationItem::system("SYS"),
                ConversationItem::user("<user_info>OS: test</user_info>"),
                marked("P0", 0),
                ConversationItem::assistant("A0"),
                marked_wake("W1", 1),
                ConversationItem::assistant("A1"),
                marked("P2", 2),
                ConversationItem::assistant("A2"),
                marked_wake("W3", 3),
                ConversationItem::assistant("A3"),
                marked("P4", 4),
                ConversationItem::assistant("A4"),
            ];
            snap.prompt_index = 5;
            snap.prompt_texts = vec![
                "P0".into(),
                "W1".into(),
                "P2".into(),
                "W3".into(),
                "P4".into(),
            ];
            actor.chat_state_handle.restore_snapshot(snap);

            // First rewind: to turn 3 (drops W3, A3, P4, A4).
            let first = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 3,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(first.success, "{first:?}");
            assert_eq!(first.prompt_text.as_deref(), Some("W3"));
            let conv = actor.chat_state_handle.get_conversation().await;
            let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();
            assert_eq!(
                texts,
                vec![
                    "SYS",
                    "<user_info>OS: test</user_info>",
                    "P0",
                    "A0",
                    "W1",
                    "A1",
                    "P2",
                    "A2",
                ],
                "first rewind keeps turns 0..=2"
            );
            assert_eq!(actor.chat_state_handle.get_prompt_index().await, 3);

            // Second rewind: to turn 1 (drops W1, A1, P2, A2).
            let second = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 1,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(second.success, "{second:?}");
            assert_eq!(second.prompt_text.as_deref(), Some("W1"));
            let conv = actor.chat_state_handle.get_conversation().await;
            let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();
            assert_eq!(
                texts,
                vec!["SYS", "<user_info>OS: test</user_info>", "P0", "A0"],
                "second rewind keeps only turn 0"
            );
            assert_eq!(actor.chat_state_handle.get_prompt_index().await, 1);

            // Picker after two rewinds offers exactly turn 0.
            let points = actor.get_rewind_points().await;
            let indices: Vec<usize> = points
                .rewind_points
                .iter()
                .map(|p| p.prompt_index)
                .collect();
            assert_eq!(indices, vec![0]);
        })
        .await;
}

/// Midpoint rewind with synthetic turns on both sides of the cut, in both marker and counting-fallback modes.
#[tokio::test(flavor = "current_thread")]
async fn rewind_to_midpoint_with_synthetic_turns_on_both_sides() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for mark_turn_starts in [false, true] {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
                let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

                let user = |text: &str, idx: usize| {
                    let mut item = ConversationItem::user(text);
                    if mark_turn_starts {
                        item.set_prompt_index(idx);
                    }
                    item
                };
                let wake = |text: &str, idx: usize| {
                    let mut item = ConversationItem::task_completed(text);
                    if mark_turn_starts {
                        item.set_prompt_index(idx);
                    }
                    item
                };
                let mut snap = actor
                    .chat_state_handle
                    .snapshot()
                    .await
                    .expect("snapshot available");
                snap.conversation = vec![
                    ConversationItem::system("SYS"),
                    ConversationItem::user("<user_info>OS: test</user_info>"),
                    user("P0", 0),
                    ConversationItem::assistant("A0"),
                    wake("W1", 1),
                    ConversationItem::assistant("A1"),
                    user("P2", 2),
                    ConversationItem::assistant("A2"),
                    wake("W3", 3),
                    ConversationItem::assistant("A3"),
                    user("P4", 4),
                    ConversationItem::assistant("A4"),
                ];
                snap.prompt_index = 5;
                snap.prompt_texts = vec![
                    "P0".into(),
                    "W1".into(),
                    "P2".into(),
                    "W3".into(),
                    "P4".into(),
                ];
                actor.chat_state_handle.restore_snapshot(snap);

                let resp = actor
                    .handle_rewind(RewindRequest {
                        approved_conflicts: None,
                        keep_conflicts: vec![],
                        target_prompt_index: 2,
                        force: true,
                        mode: RewindMode::ConversationOnly,
                    })
                    .await
                    .expect("handle_rewind ok");
                assert!(resp.success, "mark={mark_turn_starts}: {resp:?}");
                assert_eq!(resp.prompt_text.as_deref(), Some("P2"));

                let conv = actor.chat_state_handle.get_conversation().await;
                let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();
                assert_eq!(
                    texts,
                    vec![
                        "SYS",
                        "<user_info>OS: test</user_info>",
                        "P0",
                        "A0",
                        "W1",
                        "A1",
                    ],
                    "midpoint rewind keeps turns 0..=1 (mark={mark_turn_starts})"
                );
                assert_eq!(actor.chat_state_handle.get_prompt_index().await, 2);
            }
        })
        .await;
}

/// Rewind to the auto-wake turn itself (target = 1) must cut the auto-wake item and everything after it.
#[tokio::test(flavor = "current_thread")]
async fn rewind_to_synthetic_auto_wake_turn_cuts_at_the_wake() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
            let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

            let mut snap = actor
                .chat_state_handle
                .snapshot()
                .await
                .expect("snapshot available");
            snap.conversation = seed_conversation(true);
            snap.prompt_index = 3;
            snap.prompt_texts = vec![
                "P0".into(),
                "Background task abc completed".into(),
                "P2".into(),
            ];
            actor.chat_state_handle.restore_snapshot(snap);

            let resp = actor
                .handle_rewind(RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index: 1,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("handle_rewind ok");
            assert!(resp.success, "rewind should succeed: {resp:?}");

            let conv = actor.chat_state_handle.get_conversation().await;
            let texts: Vec<String> = conv.iter().map(|c| c.text_content()).collect();
            assert_eq!(
                texts,
                vec!["SYS", "<user_info>OS: test</user_info>", "P0", "A0"],
                "auto-wake turn and everything after it must be removed"
            );
            assert_eq!(actor.chat_state_handle.get_prompt_index().await, 1);
        })
        .await;
}

/// Row 48.1: the rewind picker offers what the user typed and skips the turns the runtime started by itself.
/// The session is `[U0 typed, U1 automatic, U2 typed, U3 automatic]`; the automatic turns are recorded in `updates.jsonl` by their
/// chunk marker, so the picker is told prompts 0 and 2 only, and the answer survives a restart.
#[tokio::test(flavor = "current_thread")]
async fn rewind_points_skip_runtime_started_turns() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = super::support::answering_persistence();
            let actor = create_test_actor(0, 200_000, 80, gateway_tx, persistence_tx).await;

            let mut snap = actor
                .chat_state_handle
                .snapshot()
                .await
                .expect("snapshot available");
            snap.prompt_index = 4;
            snap.prompt_texts = vec![
                "P0".into(),
                "Background task abc completed".into(),
                "P2".into(),
                "Workflow wf-1 completed".into(),
            ];
            actor.chat_state_handle.restore_snapshot(snap);

            let line = |index: usize, text: &str, automatic: bool| {
                let meta = if automatic {
                    format!(r#"{{"promptIndex":{index},"automaticTurn":true}}"#)
                } else {
                    format!(r#"{{"promptIndex":{index}}}"#)
                };
                format!(
                    r#"{{"timestamp":{index},"method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"user_message_chunk","content":{{"type":"text","text":"{text}"}},"_meta":{meta}}}}}}}"#
                )
            };
            let dir = crate::session::persistence::session_dir(&actor.session_info);
            std::fs::create_dir_all(&dir).expect("session dir");
            let updates = dir.join("updates.jsonl");
            let body = [
                line(0, "P0", false),
                line(1, "Background task abc completed", true),
                line(2, "P2", false),
                line(3, "Workflow wf-1 completed", true),
            ]
            .join("\n");
            std::fs::write(&updates, body + "\n").expect("write updates.jsonl");

            let points = actor.get_rewind_points().await;
            let _ = std::fs::remove_file(&updates);
            let offered: Vec<usize> = points
                .rewind_points
                .iter()
                .map(|p| p.prompt_index)
                .collect();
            assert_eq!(offered, vec![0, 2], "only user-typed prompts are offered");
        })
        .await;
}
