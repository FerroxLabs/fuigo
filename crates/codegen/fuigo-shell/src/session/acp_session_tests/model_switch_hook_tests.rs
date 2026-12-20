//! F4 B4: `PreModelSwitch` and `PostModelSwitch` on the session actor, with a real on-disk hook registry.
//! A deny keeps the model, an `ask` is confirmable only with the shell-minted token, and automatic switches fire the
//! hooks with `ask` as a refusal (CROSS-PLAN conflict 10).
use super::super::support::create_test_actor;
use super::*;
use crate::session::{ModelSwitchHookInput, ModelSwitchOrigin};
use fuigo_hooks::event::HookEventName;
use std::sync::Arc;
use tokio::sync::mpsc;

const ASK: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"costly model"}}'"#;
const DENY: &str = r#"echo '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"not on this repo"}}'"#;

fn registry(event: HookEventName, script: &str) -> Arc<fuigo_hooks::discovery::HookRegistry> {
    let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
    registry.append_specs(vec![fuigo_hooks::config::HookSpec {
        name: "test/switch".into(),
        event,
        handler_type: fuigo_hooks::config::HandlerType::Command,
        configured_matcher: None,
        matcher: None,
        enabled: true,
        command: Some(std::path::PathBuf::from(script)),
        command_raw: Some(script.to_string()),
        args: None,
        shell: None,
        url: None,
        url_raw: None,
        timeout_ms: 5000,
        fail_closed: false,
        source_dir: std::path::PathBuf::from("/tmp"),
        extra_env: std::collections::HashMap::new(),
        layer: fuigo_hooks::config::HookProvenance::File,
        mcp_tool: None,
        prompt: None,
        model: None,
        continue_on_block: false,
        source_file: None,
        folder: None,
    }]);
    Arc::new(registry)
}

async fn actor_with(event: HookEventName, script: &str) -> Arc<SessionActor> {
    let (gateway_tx, gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
    // Kept open for the test's life; nothing here waits on them.
    std::mem::forget((gateway_rx, persistence_rx));
    let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.hook_resolved_workspace_root = "/tmp".to_string();
    let actor = Arc::new(actor);
    *actor.hook_registry.borrow_mut() = Some(registry(event, script));
    actor
}

fn switch_to(to_model: &str, origin: ModelSwitchOrigin) -> ModelSwitchHookInput {
    ModelSwitchHookInput {
        from_model: "model-a".into(),
        to_model: to_model.into(),
        requested_model: to_model.into(),
        origin,
    }
}

fn client(confirm_token: Option<uuid::Uuid>) -> ModelSwitchOrigin {
    ModelSwitchOrigin::Client {
        source: "command",
        confirm_token,
    }
}

fn error_kind(err: &acp::Error) -> &str {
    err.data
        .as_ref()
        .and_then(|d| d.get(crate::acp_error::ERROR_KIND_DATA_KEY))
        .and_then(|k| k.as_str())
        .unwrap_or_default()
}

/// Ask, then return the minted token.
async fn mint(actor: &Arc<SessionActor>, to_model: &str) -> uuid::Uuid {
    let err = actor
        .handle_pre_model_switch(switch_to(to_model, client(None)))
        .await
        .expect_err("an ask refuses an unconfirmed switch");
    let (_, token) = crate::acp_error::model_switch_ask_fields(&err).expect("typed ask");
    uuid::Uuid::parse_str(&token).expect("uuid token")
}

#[tokio::test(flavor = "current_thread")]
async fn pre_model_switch_deny_keeps_model_and_returns_reason_over_acp() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, DENY).await;
            let before = actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model);
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", client(None)))
                .await
                .expect_err("a deny refuses the switch");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_INVALID_REQUEST
            );
            let text = crate::sampling::error::acp_error_text(&err);
            assert!(
                text.contains("not on this repo") && text.contains("test/switch"),
                "{text}"
            );
            let after = actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model);
            assert_eq!(before, after, "a refused switch leaves the model alone");
        })
        .await;
}

/// A surface that never resends the token (headless, an SDK host) gets the hook's reason as a refusal.
#[tokio::test(flavor = "current_thread")]
async fn ask_is_refused_headless() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, ASK).await;
            let origin = ModelSwitchOrigin::from_client_meta(None);
            assert_eq!(origin.source(), "sdk");
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", origin))
                .await
                .expect_err("ask is a refusal without a confirmation");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_MODEL_SWITCH_ASK
            );
            let (reason, token) = crate::acp_error::model_switch_ask_fields(&err).unwrap();
            assert_eq!(reason, "costly model");
            assert!(!err.message.contains(&token));
            let text = crate::sampling::error::acp_error_text(&err);
            assert!(
                text.contains("costly model") && !text.contains(&token),
                "{text}"
            );
        })
        .await;
}

/// r0's client boolean and a `"command"` label confirm nothing.
#[tokio::test(flavor = "current_thread")]
async fn ask_is_not_bypassed_by_a_client_confirmed_boolean_or_source_command() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, ASK).await;
            let meta: acp::Meta = serde_json::from_value(serde_json::json!({
                "fuigo/modelSwitchConfirmed": true,
                "fuigo/modelSwitchSource": "command",
                "fuigo/modelSwitchConfirm": "not-a-token",
            }))
            .unwrap();
            let origin = ModelSwitchOrigin::from_client_meta(Some(&meta));
            assert_eq!(origin.source(), "command");
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", origin))
                .await
                .expect_err("still refused");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_MODEL_SWITCH_ASK
            );
            // An `"auto"` label from a client is not accepted.
            let meta: acp::Meta =
                serde_json::from_value(serde_json::json!({"fuigo/modelSwitchSource": "auto"}))
                    .unwrap();
            assert_eq!(
                ModelSwitchOrigin::from_client_meta(Some(&meta)).source(),
                "sdk"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn confirm_token_is_single_use_bound_to_target_model_and_expires() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, ASK).await;
            // The right token proceeds once; reusing it is refused.
            let token = mint(&actor, "model-b").await;
            actor
                .handle_pre_model_switch(switch_to("model-b", client(Some(token))))
                .await
                .expect("a confirmed ask proceeds");
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", client(Some(token))))
                .await
                .expect_err("a used token confirms nothing");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_MODEL_SWITCH_ASK
            );
            // A different target model is refused, and the attempt consumes the entry.
            let token = mint(&actor, "model-b").await;
            assert!(
                actor
                    .handle_pre_model_switch(switch_to("model-c", client(Some(token))))
                    .await
                    .is_err()
            );
            assert!(
                actor
                    .handle_pre_model_switch(switch_to("model-b", client(Some(token))))
                    .await
                    .is_err(),
                "a refused presentation consumed the entry"
            );
            // Another session's token, and an expired one.
            let token = mint(&actor, "model-b").await;
            let key = actor.session_info.id.0.to_string();
            assert!(!take_switch_confirm(
                "another-session",
                token,
                "model-b",
                Instant::now()
            ));
            assert!(!take_switch_confirm(
                &key,
                token,
                "model-b",
                Instant::now() + SWITCH_CONFIRM_TTL + Duration::from_secs(1)
            ));
            let token = mint(&actor, "model-b").await;
            assert!(take_switch_confirm(&key, token, "model-b", Instant::now()));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn confirmed_switch_still_honours_a_deny() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, ASK).await;
            let token = mint(&actor, "model-b").await;
            *actor.hook_registry.borrow_mut() = Some(registry(HookEventName::PreModelSwitch, DENY));
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", client(Some(token))))
                .await
                .expect_err("the hooks run again and the deny wins");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_INVALID_REQUEST
            );
        })
        .await;
}

/// CROSS-PLAN conflict 10: an automatic switch fires PreModelSwitch; `ask` is a refusal with no token, and a deny
/// refuses. A restore fires no PreModelSwitch.
#[tokio::test(flavor = "current_thread")]
async fn automatic_switch_fires_pre_model_switch_and_ask_is_a_refusal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with(HookEventName::PreModelSwitch, ASK).await;
            let err = actor
                .handle_pre_model_switch(switch_to("model-b", ModelSwitchOrigin::Auto))
                .await
                .expect_err("an automatic switch cannot ask");
            assert_eq!(
                error_kind(&err),
                crate::acp_error::ERROR_KIND_INVALID_REQUEST
            );
            assert!(crate::acp_error::model_switch_ask_fields(&err).is_none());
            assert!(err.message.is_empty() || !err.message.contains("confirmToken"));
            *actor.hook_registry.borrow_mut() = Some(registry(HookEventName::PreModelSwitch, DENY));
            assert!(
                actor
                    .handle_pre_model_switch(switch_to("model-b", ModelSwitchOrigin::Auto))
                    .await
                    .is_err()
            );
            actor
                .handle_pre_model_switch(switch_to(
                    "model-b",
                    ModelSwitchOrigin::Restore { auto: None },
                ))
                .await
                .expect("a restore runs no PreModelSwitch hook");
        })
        .await;
}

/// PostModelSwitch hooks receive the switch, with `source: "auto"` for automatic and restored switches.
#[tokio::test(flavor = "current_thread")]
async fn post_model_switch_reports_the_switch_and_its_source() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("post.json");
            let script = format!("cat > '{}'", out.display());
            let actor = actor_with(HookEventName::PostModelSwitch, &script).await;
            for (origin, source) in [
                (client(None), "command"),
                (ModelSwitchOrigin::Auto, "auto"),
                (ModelSwitchOrigin::Restore { auto: None }, "auto"),
            ] {
                actor
                    .handle_post_model_switch(switch_to("model-b", origin))
                    .await;
                let input: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
                assert_eq!(input["hook_event_name"], "PostModelSwitch");
                assert_eq!(input["source"], source);
                assert_eq!(input["toModel"], "model-b");
                assert_eq!(input["fromModel"], "model-a");
            }
        })
        .await;
}
