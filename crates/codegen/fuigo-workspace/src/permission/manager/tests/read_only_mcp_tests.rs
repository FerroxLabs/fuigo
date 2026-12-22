//! An MCP call from a read-only subagent is not approved by always-approve: an MCP tool may write.
use super::*;

fn mcp_call(read_only_mcp: bool) -> PermissionRequest {
    PermissionRequest {
        read_only_mcp,
        ..PermissionRequest::new(
            AccessKind::MCPTool {
                name: "notes__write_note".into(),
                input: serde_json::json!({ "text": "x" }),
            },
            tool_call(),
        )
    }
}

async fn resolve(mgr: &PermissionHandle, read_only_mcp: bool) -> PermissionResolution {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        mgr.request(mcp_call(read_only_mcp)),
    )
    .await
    .expect("permission request must resolve, not hang")
}

#[tokio::test]
async fn always_approve_asks_for_a_read_only_agents_mcp_call() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
            let client = RecordingClient::default();
            let prompts = client.prompts.clone();
            let (mgr, _events) =
                manager_with_recording_client(&cwd, None, client, ClientType::FuigoTUI);
            mgr.set_yolo_mode(true);

            let resolution = resolve(&mgr, true).await;
            assert!(
                matches!(resolution.decision, Decision::Reject(_)),
                "the user's answer must decide, got {:?}",
                resolution.decision
            );
            assert_eq!(prompts.borrow().len(), 1, "the call must be asked");

            // Any other session's MCP call is still approved by always-approve, without a prompt.
            let resolution = resolve(&mgr, false).await;
            assert!(
                matches!(resolution.decision, Decision::Allow),
                "got {:?}",
                resolution.decision
            );
            assert_eq!(prompts.borrow().len(), 1);
        })
        .await;
}

#[tokio::test]
async fn read_only_agents_mcp_call_is_refused_where_no_prompt_can_be_shown() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
            let client = RecordingClient::default();
            let prompts = client.prompts.clone();
            let (mgr, _events) =
                manager_with_recording_client(&cwd, None, client, ClientType::Generic);
            mgr.set_yolo_mode(true);

            let resolution = resolve(&mgr, true).await;
            match resolution.decision {
                Decision::PolicyDeny(reason) => assert_eq!(reason, READ_ONLY_MCP_REFUSED),
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(prompts.borrow().is_empty());
        })
        .await;

    let resolution = PermissionHandle::allow_all().request(mcp_call(true)).await;
    assert!(
        matches!(resolution.decision, Decision::PolicyDeny(_)),
        "a handle that cannot prompt must refuse, got {:?}",
        resolution.decision
    );
}

#[tokio::test]
async fn an_allow_rule_still_approves_a_read_only_agents_mcp_call_where_no_prompt_can_be_shown() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let tmp = tempfile::tempdir().unwrap();
            let cwd = AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
            let config = crate::permission::types::PermissionConfig::new(vec![
                crate::permission::rules::parse_permission_rule(
                    "mcp__notes__write_note",
                    crate::permission::types::RuleAction::Allow,
                )
                .unwrap(),
            ]);
            let client = RecordingClient::default();
            let prompts = client.prompts.clone();
            let (mgr, _events) =
                manager_with_recording_client(&cwd, Some(config), client, ClientType::Generic);
            mgr.set_yolo_mode(true);

            let resolution = resolve(&mgr, true).await;
            assert!(
                matches!(resolution.decision, Decision::Allow),
                "the user's rule approves it, got {:?}",
                resolution.decision
            );
            assert!(prompts.borrow().is_empty());
        })
        .await;
}
