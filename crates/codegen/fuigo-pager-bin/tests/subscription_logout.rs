//! Plain CLI logout removes subscription credentials before the next token lookup.

use fuigo_shell::auth::subscription::{SubscriptionError, SubscriptionProvider, SubscriptionStore};

fn pager_binary() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("PAGER_BINARY") {
        return std::path::absolute(path).expect("absolute pager binary path");
    }
    option_env!("CARGO_BIN_EXE_fuigo-pager")
        .map(std::path::PathBuf::from)
        .expect("pager binary supplied by the build server")
}

async fn logout(sandbox: &fuigo_test_support::TestSandbox, enabled: bool) -> std::process::Output {
    let mut command = tokio::process::Command::new(pager_binary());
    command
        .args(["--no-auto-update", "logout"])
        .env_clear()
        .envs(sandbox.env())
        .env("FUIGO_CHATGPT_PLAN", if enabled { "1" } else { "0" })
        .current_dir(sandbox.workspace())
        .kill_on_drop(true);
    tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
        .await
        .expect("logout completed before deadline")
        .expect("run logout")
}

#[tokio::test]
async fn plain_logout_deletes_all_subscription_tokens_and_requires_sign_in() {
    let sandbox = fuigo_test_support::TestSandbox::builder().build();
    let subscriptions = sandbox.fuigo_home().join("subscriptions");
    std::fs::create_dir_all(&subscriptions).unwrap();
    let credentials = subscriptions.join("credentials.json");
    std::fs::write(
        &credentials,
        serde_json::to_vec(&serde_json::json!({
            "chatgpt": {
                "selected": "a",
                "accounts": {"a": {
                    "provider": "chatgpt",
                    "issuer": "https://auth.openai.com",
                    "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
                    "account": "a",
                    "access_token": "fake-access",
                    "refresh_token": "fake-refresh",
                    "expires_at": 4102444800_u64,
                    "refresh_pending": false
                }}
            },
            "xai": {
                "selected": "b",
                "accounts": {"b": {
                    "provider": "xai",
                    "issuer": "https://auth.x.ai",
                    "client_id": "b1a00492-073a-47ea-816f-4c329264a828",
                    "account": "b",
                    "access_token": "fake-access",
                    "refresh_token": "fake-refresh",
                    "expires_at": 4102444800_u64,
                    "refresh_pending": false
                }}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let store = SubscriptionStore::new(sandbox.fuigo_home());
    for provider in [SubscriptionProvider::Chatgpt, SubscriptionProvider::Xai] {
        assert_eq!(store.status(provider).await.unwrap().len(), 1);
    }
    let output = logout(&sandbox, false).await;
    assert!(output.status.success());
    assert!(!subscriptions.join("credentials-plan.json").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("OpenAI"));
    assert!(!credentials.exists());
    assert!(String::from_utf8_lossy(&output.stdout).contains("provider tokens were not revoked"));
    for provider in [SubscriptionProvider::Chatgpt, SubscriptionProvider::Xai] {
        assert!(matches!(
            store.access(provider, None).await,
            Err(SubscriptionError::LoginRequired)
        ));
    }
    assert!(!credentials.exists());
}

#[tokio::test]
async fn disabled_plan_is_cleared_locally_with_a_revocation_warning() {
    let sandbox = fuigo_test_support::TestSandbox::builder().build();
    let root = sandbox.fuigo_home().join("subscriptions");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("credentials-plan.json");
    let registration = |id: &str| {
        serde_json::json!({
            "client_id":id, "subject":id,
            "tokens":{"access_token":"initial","refresh_token":"next","expires_at":1,
                      "scope":"openid","refresh_pending":false}
        })
    };
    let mut data = serde_json::json!({
        "ext_agent_host_id":"urn:uuid:00000000-0000-4000-8000-000000000000",
        "selected":0, "welcomed":true, "registrations":[registration("first"), registration("second")]
    });
    std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    let output = logout(&sandbox, false).await;
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("OpenAI revocation was not confirmed")
    );
    for r in data["registrations"].as_array_mut().unwrap() {
        r["tokens"] = serde_json::Value::Null;
    }
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(saved == data);
}

#[tokio::test]
async fn damaged_plan_fails_after_other_sign_outs() {
    let sandbox = fuigo_test_support::TestSandbox::builder().build();
    let root = sandbox.fuigo_home().join("subscriptions");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("credentials-plan.json"), b"{").unwrap();
    std::fs::write(root.join("credentials.json"), b"{}").unwrap();
    let auth = sandbox.fuigo_home().join("auth.json");
    let session = serde_json::json!({
        (fuigo_shell::auth::UNCONFIGURED_AUTH_SCOPE): {
            "key":"session", "auth_mode":"oidc", "user_id":"account",
            "create_time":"2025-01-01T00:00:00Z", "expires_at":"2099-01-01T00:00:00Z"
        }
    });
    std::fs::write(&auth, serde_json::to_vec(&session).unwrap()).unwrap();
    let output = logout(&sandbox, true).await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("subscription credential storage failed")
    );
    assert!(!root.join("credentials.json").exists());
    assert!(std::fs::read_to_string(auth).unwrap().trim() == "{}");
    assert!(std::fs::read(root.join("credentials-plan.json")).unwrap() == b"{");
}
