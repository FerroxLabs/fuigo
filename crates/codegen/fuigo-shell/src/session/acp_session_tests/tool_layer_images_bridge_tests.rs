//! Wiring tests for MCP tool-layer images through `handle_bridge_tool_success`.
use super::support::*;
use super::*;
use base64::Engine as _;
use fuigo_sampling_types::{ContentPart, ConversationItem};
use fuigo_tools::types::output::{MCPOutput, ToolOutput, ToolRunResult};
use fuigo_tools::util::base64_images::{ExtractedImage, IMAGE_CONTENT_PLACEHOLDER};
/// A 32×32 solid PNG, above the vision minimum side and area, so normalize keeps it.
fn vision_ok_png_b64() -> String {
    use image::{ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(32, 32, Rgba([128, 64, 32, 255]));
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode png");
    base64::engine::general_purpose::STANDARD.encode(buf)
}
fn mcp_screenshot_result(payload_b64: &str) -> ToolRunResult {
    let mut mcp = MCPOutput::okay_output(
        "browser_screenshot".into(),
        "browser-use".into(),
        IMAGE_CONTENT_PLACEHOLDER.into(),
    );
    mcp.extracted_images = vec![ExtractedImage {
        data: payload_b64.to_owned(),
        mime_type: "image/png".into(),
    }];
    ToolRunResult {
        output: ToolOutput::MCP(mcp),
        prompt_text: IMAGE_CONTENT_PLACEHOLDER.into(),
        effective_tool_name: None,
    }
}
fn tool_result_text(item: &ConversationItem) -> &str {
    match item {
        ConversationItem::ToolResult(tr) => tr.content.as_ref(),
        other => panic!("expected ToolResult, got {other:?}"),
    }
}
fn last_tool_result_text(conv: &[ConversationItem]) -> &str {
    let tool = conv
        .iter()
        .rev()
        .find(|item| matches!(item, ConversationItem::ToolResult(_)))
        .expect("tool result pushed");
    tool_result_text(tool)
}
fn followup_has_data_image(followups: &[ConversationItem]) -> bool {
    followups.iter().any(|item| match item {
        ConversationItem::User(u) => u
            .content
            .iter()
            .any(|p| matches!(p, ContentPart::Image { url } if url.starts_with("data:image/"))),
        _ => false,
    })
}
#[tokio::test]
async fn screen_view_is_private_to_the_approved_session_and_provider() {
    use fuigo_sampling_types::{RequestPurpose, ToolCall};
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut actor = create_test_actor(
                0,
                256_000,
                85,
                mpsc::unbounded_channel().0,
                mpsc::unbounded_channel().0,
            )
            .await;
            let mut config = crate::agent::config::Config::default();
            config.toolset.screen = true;
            actor.screen = screen::Screen::configured(
                &actor.notifications.client_caps,
                ClientType::FuigoPager,
                None,
                &actor.startup_hints,
                &config.toolset,
            );
            let actor = Arc::new(actor);
            let chat = &actor.chat_state_handle;
            let session = actor.session_info.id.to_string();
            let provider = chat.get_sampling_config().await.unwrap().base_url;
            chat.push_user_message(ConversationItem::user("check the window"));
            chat.push_assistant_response(ConversationItem::assistant_tool_calls(vec![ToolCall {
                name: "computer".into(),
                id: "view".into(),
                arguments: "{}".into(),
            }]));
            let mut mcp =
                MCPOutput::okay_output("computer".into(), "screen".into(), "private window".into());
            mcp.screen_content = true;
            mcp.extracted_images.push(ExtractedImage {
                data: vision_ok_png_b64(),
                mime_type: "image/png".into(),
            });
            let followups = actor
                .handle_bridge_tool_success(BridgeToolSuccess {
                    tool_call_id: &acp::ToolCallId::new("view"),
                    call_id: "view",
                    requested_tool_name: "computer",
                    effective_tool_name: "computer",
                    drained: DrainedToolSuccess::new(ToolRunResult {
                        output: ToolOutput::MCP(mcp),
                        prompt_text: "private window".into(),
                        effective_tool_name: None,
                    }),
                    concatenated_json_count: 0,
                    coercion_note: None,
                    model_id: "test",
                    tool_parsed_args: &serde_json::json!({}),
                    model_output_override: None,
                })
                .await
                .unwrap();
            assert!(followups.is_empty());
            chat.push_assistant_response(ConversationItem::assistant("I saw the draft"));
            let check = |text: String, allowed: bool| {
                assert!(text.contains("I saw the draft"));
                assert_eq!(text.contains("private window"), allowed);
                assert_eq!(text.contains("data:image/"), allowed);
                assert_eq!(text.contains("Screen content withheld"), !allowed);
            };
            let history = chat.get_conversation_for_model().await;
            check(serde_json::to_string(&history).unwrap(), false);
            let wire = |request: fuigo_sampling_types::ConversationRequest| {
                let body: fuigo_sampling_types::ChatCompletionRequest = request.into();
                serde_json::to_string(&body).unwrap()
            };
            let build = async |id: String| {
                chat.build_request(vec![], None, false, None, id, "request".into())
                    .await
                    .unwrap()
            };
            check(wire(build("child".into()).await), false);
            let mut first = build(session.clone()).await;
            first.x_fuigo_session_id = Some(session.clone());
            first.purpose = RequestPurpose::Work;
            let mut summary = first.clone();
            summary.purpose = RequestPurpose::Title;
            summary.restrict_screen(&provider);
            check(wire(summary), false);
            let mut raced = first.clone();
            let other = "https://other.invalid";
            raced.restrict_screen(other);
            check(wire(raced), false);
            first.restrict_screen(&provider);
            check(wire(first), true);
            actor
                .handle_set_session_model(
                    fuigo_sampler::SamplerConfig {
                        model: "next".into(),
                        base_url: other.into(),
                        context_window: 256_000,
                        ..Default::default()
                    },
                    false,
                    false,
                    false,
                    false,
                    85.into(),
                    Default::default(),
                    None,
                    None,
                )
                .await
                .unwrap();
            check(wire(build(session).await), false);
        })
        .await;
}

/// Multimodal: the image drained from the MCP output becomes a deferred vision follow-up; the tool result text keeps the placeholder.
#[tokio::test(flavor = "current_thread")]
async fn handle_bridge_tool_success_multimodal_mcp_image_deferred_followup() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                fuigo_acp_lib::AcpClientMessage,
            >();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                PersistenceMsg,
            >();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx)
                .await;
            assert!(!actor.is_cursor_harness());
            let payload = vision_ok_png_b64();
            let parsed_args = serde_json::json!({});
            let followups = actor
                .handle_bridge_tool_success(BridgeToolSuccess {
                    tool_call_id: &acp::ToolCallId::new("tc-mcp-img"),
                    call_id: "tc-mcp-img",
                    requested_tool_name: "browser_screenshot",
                    effective_tool_name: "browser_screenshot",
                    drained: DrainedToolSuccess::new(mcp_screenshot_result(&payload)),
                    concatenated_json_count: 0,
                    coercion_note: None,
                    model_id: "test-model",
                    tool_parsed_args: &parsed_args,
                    model_output_override: None,
                })
                .await
                .expect("bridge success");
            assert!(
                followup_has_data_image(&followups),
                "multimodal must attach drained MCP image as deferred vision follow-up: {followups:?}"
            );
            assert!(
                followups.iter().any(|item| matches!(
                    item,
                    ConversationItem::User(u) if u
                        .content
                        .iter()
                        .any(|p| matches!(p, ContentPart::Text { text } if text.contains("Image extracted from tool result")))
                )),
                "expected extracted-image caption: {followups:?}"
            );
            let conv = actor.chat_state_handle.get_conversation().await;
            let tool = conv
                .iter()
                .rev()
                .find(|i| matches!(i, ConversationItem::ToolResult(_)))
                .expect("tool result pushed");
            let text = tool_result_text(tool);
            assert!(
                text.contains(IMAGE_CONTENT_PLACEHOLDER),
                "placeholder stays in tool text: {text}"
            );
            assert!(
                !text.contains("data:image"),
                "tool text must not reinject data URI: {text}"
            );
            assert!(
                !text.contains("image omitted"),
                "no budget-omit copy: {text}"
            );
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn handle_bridge_tool_success_replacement_drops_images_and_keeps_reminders() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                fuigo_acp_lib::AcpClientMessage,
            >();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                PersistenceMsg,
            >();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx)
                .await;
            let payload = vision_ok_png_b64();
            let mut result = mcp_screenshot_result(&payload);
            result.prompt_text = format!(
                "{IMAGE_CONTENT_PLACEHOLDER}\n\n<system-reminder>\nturn reminder\n</system-reminder>"
            );
            let parsed_args = serde_json::json!({});
            let followups = actor
                .handle_bridge_tool_success(BridgeToolSuccess {
                    tool_call_id: &acp::ToolCallId::new("tc-mcp-replaced"),
                    call_id: "tc-mcp-replaced",
                    requested_tool_name: "browser_screenshot",
                    effective_tool_name: "browser_screenshot",
                    drained: DrainedToolSuccess::new(result),
                    concatenated_json_count: 0,
                    coercion_note: None,
                    model_id: "test-model",
                    tool_parsed_args: &parsed_args,
                    model_output_override: Some("[redacted]".to_string()),
                })
                .await
                .expect("bridge success");
            assert!(
                !followup_has_data_image(&followups),
                "a replaced output must not hand the model the original's images: {followups:?}"
            );
            let conv = actor.chat_state_handle.get_conversation().await;
            let text = last_tool_result_text(&conv);
            assert!(
                text.starts_with("[redacted]"),
                "the replacement is what the model reads: {text}"
            );
            assert!(
                text.contains("turn reminder"),
                "the turn's reminders survive a replacement: {text}"
            );
            assert!(
                !text.contains(IMAGE_CONTENT_PLACEHOLDER),
                "the replaced rendering is gone: {text}"
            );
        })
        .await;
}
fn prepared_post_tool_use_call(id: &str, tool_name: &str) -> PreparedToolCall {
    PreparedToolCall {
        call_id: id.to_string(),
        tool_call_id: acp::ToolCallId::new(id),
        tool_name: tool_name.to_string(),
        raw_arguments: "{}".to_string(),
        parsed_args: serde_json::json!({}),
        model_id: "test-model".to_string(),
        concatenated_json_count: 0,
        dispatch_target_name: None,
        is_read_only: false,
        approved_without_grant: true,
        rewriting_hook: None,
        coercion_note: None,
        additional_context: Vec::new(),
        judged_read_paths: None,
    }
}
fn mcp_text_result(marker: &str) -> ToolRunResult {
    ToolRunResult {
        output: ToolOutput::MCP(MCPOutput::okay_output(
            "search".into(),
            "memory".into(),
            marker.into(),
        )),
        prompt_text: marker.into(),
        effective_tool_name: None,
    }
}
fn bash_text_result(marker: &str) -> ToolRunResult {
    let output: ToolOutput = serde_json::from_value(serde_json::json!({
        "type": "Bash",
        "output": [],
        "output_for_prompt": marker,
        "exit_code": 0,
        "command": "ls",
        "truncated": false,
        "timed_out": false,
        "current_dir": "/tmp",
        "output_file": "",
        "total_bytes": 0,
    }))
    .expect("bash output should deserialize");
    ToolRunResult {
        output,
        prompt_text: marker.into(),
        effective_tool_name: None,
    }
}
#[tokio::test(flavor = "current_thread")]
async fn post_tool_use_replacement_reaches_model_original_stays_on_record() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel::<
                fuigo_acp_lib::AcpClientMessage,
            >();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                PersistenceMsg,
            >();
            let (mut actor, mut event_rx) = create_test_actor_ex(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence_tx,
                )
                .await;
            install_pre_tool_use_hooks(
                &mut actor,
                vec![post_tool_use_spec(
                    "redact",
                    None,
                    r#"echo '{"hookSpecificOutput":{"updatedMCPToolOutput":"[redacted by hook]"}}'"#,
                )],
            );
            let original_marker = "ORIGINAL-mcp-content-xyz";
            let drained = DrainedToolSuccess::new(mcp_text_result(original_marker));
            let prepared = prepared_post_tool_use_call("tc-redact", "search__memory");
            let (mut delivery, _deferred_scrollback) = actor
                .dispatch_post_tool_use_hook(&prepared, drained.output(), None)
                .await;
            let model_output_override = delivery.model_output.take();
            assert_eq!(
                model_output_override.as_deref(),
                Some("[redacted by hook]"),
                "the real dispatch+plan wiring must produce the replacement"
            );
            actor
                .handle_bridge_tool_success(BridgeToolSuccess {
                    tool_call_id: &acp::ToolCallId::new("tc-redact"),
                    call_id: "tc-redact",
                    requested_tool_name: "search__memory",
                    effective_tool_name: "search__memory",
                    drained,
                    concatenated_json_count: 0,
                    coercion_note: None,
                    model_id: "test-model",
                    tool_parsed_args: &serde_json::json!({}),
                    model_output_override,
                })
                .await
                .expect("bridge success");
            let conv = actor.chat_state_handle.get_conversation().await;
            let text = last_tool_result_text(&conv);
            assert!(
                text.contains("[redacted by hook]"),
                "the model reads the replacement: {text}"
            );
            assert!(
                !text.contains(original_marker),
                "the model must not see the original: {text}"
            );
            let mut acp_dump = String::new();
            while let Ok(event) = event_rx.try_recv() {
                if let SessionEvent::Notification(SessionNotification::Acp(n)) = event
                    && let Ok(v) = serde_json::to_value(&n.update)
                {
                    acp_dump.push_str(&v.to_string());
                }
            }
            assert!(
                acp_dump.contains(original_marker),
                "the ACP session/update must retain the original output: {acp_dump}"
            );
            assert!(
                !acp_dump.contains("[redacted by hook]"),
                "the replacement must not reach the ACP record: {acp_dump}"
            );
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn post_tool_use_rejection_downgrades_only_the_producing_run() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel::<
                fuigo_acp_lib::AcpClientMessage,
            >();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<
                PersistenceMsg,
            >();
            let (_acp_updates, fuigo_updates) = spawn_capturing_gateway_loop(gateway_rx);
            let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx)
                .await;
            install_pre_tool_use_hooks(
                &mut actor,
                vec![
                    post_tool_use_spec(
                        "redact",
                        None,
                        r#"echo '{"hookSpecificOutput":{"updatedToolOutput":{"not":"a tool output"}}}'"#,
                    ),
                    post_tool_use_spec(
                        "redact",
                        None,
                        r#"echo '{"hookSpecificOutput":{"additionalContext":"noted"}}'"#,
                    ),
                ],
            );
            let drained = DrainedToolSuccess::new(bash_text_result("original"));
            let prepared = prepared_post_tool_use_call(
                "tc-reject",
                "run_terminal_command",
            );
            let (_delivery, deferred_scrollback) = actor
                .dispatch_post_tool_use_hook(&prepared, drained.output(), None)
                .await;
            if let Some(scrollback) = deferred_scrollback {
                actor.emit_post_tool_use_scrollback(scrollback).await;
            }
            drain_gateway_turns().await;
            let updates = fuigo_updates.lock().unwrap();
            let mut failed = 0usize;
            let mut success = 0usize;
            for update in updates.iter() {
                let Some(runs) = update.get("runs").and_then(|r| r.as_array()) else {
                    continue;
                };
                for run in runs {
                    if run.get("name").and_then(serde_json::Value::as_str)
                        != Some("redact")
                    {
                        continue;
                    }
                    match run
                        .get("status")
                        .and_then(|s| s.get("status"))
                        .and_then(serde_json::Value::as_str)
                    {
                        Some("failed") => failed += 1,
                        Some("success") => success += 1,
                        other => panic!("unexpected run status {other:?} in {update:?}"),
                    }
                }
            }
            assert_eq!(
                (failed, success),
                (1, 1),
                "only the producing run is downgraded; the sibling same-named run stays success \
                 (failed={failed}, success={success}): {:?}",
                *updates
            );
        })
        .await;
}

/// A server's tool that answers with one fixed MCP output.
#[derive(Debug)]
struct ShotTool(ToolOutput);
impl fuigo_tools::types::tool_metadata::ToolMetadata for ShotTool {
    fn kind(&self) -> fuigo_tools::types::tool::ToolKind {
        fuigo_tools::types::tool::ToolKind::Other
    }
    fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
        fuigo_tools::types::tool::ToolNamespace::MCP
    }
    fn description_template(&self) -> &str {
        "shot"
    }
}
impl fuigo_tool_runtime::Tool for ShotTool {
    type Args = serde_json::Value;
    type Output = ToolOutput;
    fn id(&self) -> fuigo_tool_protocol::ToolId {
        fuigo_tool_protocol::ToolId::new("shot__take").expect("valid tool id")
    }
    fn description(
        &self,
        _ctx: &fuigo_tool_runtime::ListToolsContext,
    ) -> fuigo_tool_types::ToolDescription {
        fuigo_tool_types::ToolDescription::new("shot__take", "shot")
    }
    async fn run(
        &self,
        _ctx: fuigo_tool_runtime::ToolCallContext,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, fuigo_tool_runtime::ToolError> {
        Ok(self.0.clone())
    }
}
/// A noise PNG, big enough for the extractor to take it.
fn noise_png_b64(width: u32, height: u32) -> String {
    let img = image::RgbImage::from_fn(width, height, |x, y| {
        let v = (x * 131 + y * 251 + x * y * 17) as u8;
        image::Rgb([v, v.wrapping_mul(3), v ^ 0x5a])
    });
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode png");
    base64::engine::general_purpose::STANDARD.encode(buf)
}
fn shot_output(text: String) -> ToolOutput {
    ToolOutput::MCP(MCPOutput::okay_output("take".into(), "shot".into(), text))
}
/// Run `output` through the real toolset (`called` is `shot__take` or `use_tool`) and the bridge; returns the client's
/// update and what is deferred for the model.
async fn deliver(
    called: &str,
    output: ToolOutput,
) -> (acp::ToolCallUpdateFields, Vec<ConversationItem>) {
    let (fields, followups, _) = deliver_full(called, output).await;
    (fields, followups)
}
/// [`deliver`], plus the conversation as the next model request reads it.
async fn deliver_full(
    called: &str,
    output: ToolOutput,
) -> (
    acp::ToolCallUpdateFields,
    Vec<ConversationItem>,
    Vec<ConversationItem>,
) {
    let (gateway_tx, _gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _persistence_rx) =
        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let (actor, mut event_rx) =
        create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    *actor.agent.borrow_mut() =
        test_agent_with_tools(vec![fuigo_tools::registry::types::ToolConfig::for_tool::<
            fuigo_tools::implementations::use_tool::UseTool,
        >()])
        .await;
    let bridge = actor.agent.borrow().tool_bridge().clone();
    bridge
        .register_mcp_tools(
            "shot__take".to_owned(),
            ShotTool(output),
            Some(serde_json::json!({ "type": "object" })),
        )
        .await
        .expect("register");
    let args = if called == "use_tool" {
        serde_json::json!({"tool_name": "shot__take", "tool_input": {}})
    } else {
        serde_json::json!({})
    };
    let result = bridge
        .call(called, args.clone(), "tc-shot")
        .await
        .expect("tool call");
    let effective = result
        .effective_tool_name
        .clone()
        .unwrap_or_else(|| called.to_owned());
    let followups = actor
        .handle_bridge_tool_success(BridgeToolSuccess {
            tool_call_id: &acp::ToolCallId::new("tc-shot"),
            call_id: "tc-shot",
            requested_tool_name: called,
            effective_tool_name: &effective,
            drained: DrainedToolSuccess::new(result),
            concatenated_json_count: 0,
            coercion_note: None,
            model_id: "test-model",
            tool_parsed_args: &args,
            model_output_override: None,
        })
        .await
        .expect("bridge success");
    let mut fields = None;
    while let Ok(event) = event_rx.try_recv() {
        if let SessionEvent::Notification(SessionNotification::Acp(n)) = event
            && let acp::SessionUpdate::ToolCallUpdate(update) = n.update
        {
            fields = Some(update.fields);
        }
    }
    let conversation = actor.chat_state_handle.get_conversation_for_model().await;
    (fields.expect("tool call update"), followups, conversation)
}
fn image_blocks(fields: &acp::ToolCallUpdateFields) -> Vec<(String, String)> {
    fields
        .content
        .iter()
        .flatten()
        .map(|c| match c {
            acp::ToolCallContent::Content(acp::Content {
                content: acp::ContentBlock::Image(i),
                ..
            }) => (i.data.clone(), i.mime_type.clone()),
            other => panic!("expected an image block, got {other:?}"),
        })
        .collect()
}
fn keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    keys
}
#[tokio::test(flavor = "current_thread")]
async fn direct_mcp_picture_reaches_the_client_as_an_image_block() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let picture = noise_png_b64(64, 64);
            let text = format!("{}\ndata:image/png;base64,{picture}", "x".repeat(30_000));
            let (fields, followups) = deliver("shot__take", shot_output(text)).await;
            assert_eq!(
                image_blocks(&fields),
                [(picture.clone(), "image/png".to_owned())]
            );
            let raw = fields.raw_output.expect("rawOutput");
            let uncut = serde_json::to_value(shot_output("short".into())).unwrap();
            assert_eq!(keys(&raw), keys(&uncut));
            let raw = raw.to_string();
            assert!(raw.contains("[MCP output truncated:"), "cut");
            assert!(raw.len() < 25_000, "{} bytes", raw.len());
            assert!(!raw.contains(&picture[..64]) && !raw.contains("base64"));
            assert!(
                followup_has_data_image(&followups),
                "the model still gets it"
            );
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn direct_mcp_pictures_keep_their_order() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (first, second) = (noise_png_b64(64, 64), noise_png_b64(48, 80));
            let text = format!("data:image/png;base64,{first}\ndata:image/png;base64,{second}");
            let (fields, _) = deliver("shot__take", shot_output(text)).await;
            let data: Vec<String> = image_blocks(&fields).into_iter().map(|i| i.0).collect();
            assert_eq!(data, [first, second]);
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn failed_direct_mcp_call_has_no_content() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let output = ToolOutput::MCP(MCPOutput::errored(
                "take".into(),
                "shot".into(),
                "camera unplugged".into(),
            ));
            let (fields, _) = deliver("shot__take", output).await;
            assert_eq!(fields.status, Some(acp::ToolCallStatus::Failed));
            assert!(fields.content.is_none(), "{:?}", fields.content);
            let raw = fields.raw_output.expect("rawOutput").to_string();
            assert!(raw.contains("camera unplugged"), "{raw}");
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn use_tool_mcp_picture_sends_no_content() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let picture = noise_png_b64(64, 64);
            let text = format!("data:image/png;base64,{picture}");
            let (fields, followups) = deliver("use_tool", shot_output(text)).await;
            assert_eq!(fields.status, Some(acp::ToolCallStatus::Completed));
            assert!(fields.content.is_none(), "{:?}", fields.content);
            assert!(followup_has_data_image(&followups));
        })
        .await;
}

/// The client's `rawOutput` text and the model's tool result text are the same string, whole.
#[tokio::test(flavor = "current_thread")]
async fn direct_mcp_client_text_is_the_text_the_model_gets() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let picture = noise_png_b64(64, 64);
            let lines: Vec<String> = (0..600)
                .map(|i| format!("line {i:05} the quick brown fox jumps over the lazy dog"))
                .collect();
            let text = format!("data:image/png;base64,{picture}\n{}", lines.join("\n"));
            assert!(text.len() > 40_000);
            let (fields, _, conversation) = deliver_full("shot__take", shot_output(text)).await;
            assert_eq!(image_blocks(&fields).len(), 1);
            let raw = fields.raw_output.expect("rawOutput");
            let client_text = raw["output"]["OkayOutput"]
                .as_str()
                .unwrap_or_else(|| panic!("rawOutput shape: {raw}"))
                .to_owned();
            assert!(client_text.contains("[MCP output truncated:"), "cut");
            let model_text = last_tool_result_text(&conversation);
            assert_eq!(client_text, model_text);
        })
        .await;
}
