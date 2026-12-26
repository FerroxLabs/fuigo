//! A key saved with `fuigo/setApiKey` reaches the sessions that are already open.

use std::sync::Arc;

use agent_client_protocol as acp;
use fuigo_test_support::EnvGuard;

use super::make_test_handle;
use crate::session::SessionCommand;

/// A session open on key A keeps sending A when the user signs in again: the new key arrives with `setApiKey`, and the
/// `authenticate` that follows carries no key. Mock endpoints and invented keys only.
#[tokio::test]
async fn set_api_key_reaches_open_sessions() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _a = EnvGuard::unset("FUIGO_API_KEY");
    let _b = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let _c = EnvGuard::unset("FLUX_API_KEY");
    let mut cfg = crate::agent::config::Config::default();
    cfg.endpoints.fuigo_api_base_url = "http://127.0.0.1:9/v1".into();
    cfg.endpoints.cli_chat_proxy_base_url = Some("http://127.0.0.1:9/v1".into());
    tokio::task::LocalSet::new()
        .run_until(async {
            let auth = Arc::new(crate::auth::AuthManager::new(
                home.path(),
                Default::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::MvpAgent::new(
                fuigo_acp_lib::AcpAgentGatewaySender::new(tx),
                &cfg,
                auth,
                None,
            )
            .expect("valid test config");
            agent.sampling_config.borrow_mut().api_key = Some("invented-key-a".into());
            let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut handle = make_test_handle("test-model", false, None);
            handle.cmd_tx = cmd_tx;
            agent.insert_resident(&acp::SessionId::new("open-session"), handle);

            let params =
                serde_json::value::to_raw_value(&serde_json::json!({ "key": "invented-key-b" }))
                    .unwrap();
            crate::extensions::auth::handle(
                &agent,
                &acp::ExtRequest::new("fuigo/setApiKey", params.into()),
            )
            .await
            .expect("set the key");

            let Ok(SessionCommand::ReplaceApiKey { old, new }) = cmd_rx.try_recv() else {
                panic!("the open session was not told about the new key");
            };
            assert_eq!(
                (old.as_str(), new.as_str()),
                ("invented-key-a", "invented-key-b")
            );
            assert_eq!(
                agent.sampling_config.borrow().api_key.as_deref(),
                Some("invented-key-b")
            );
        })
        .await;
}

/// The agent's own copy of a model's key is not overwritten by a new Flux key, through either way of giving one.
#[tokio::test]
async fn a_new_key_leaves_the_agents_copy_of_a_model_key() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _a = EnvGuard::set("FUIGO_API_KEY", "invented-flux-key");
    let toml = toml::from_str(
        "[model.own]\nmodel = \"own\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"invented-own-key\"\ncontext_window = 128000\n",
    )
    .unwrap();
    let mut cfg = crate::agent::config::Config::new_from_toml_cfg(&toml).expect("test config");
    cfg.endpoints.fuigo_api_base_url = "http://127.0.0.1:9/v1".into();
    cfg.endpoints.cli_chat_proxy_base_url = Some("http://127.0.0.1:9/v1".into());
    tokio::task::LocalSet::new()
        .run_until(async {
            let auth = Arc::new(crate::auth::AuthManager::new(
                home.path(),
                Default::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::MvpAgent::new(
                fuigo_acp_lib::AcpAgentGatewaySender::new(tx),
                &cfg,
                auth,
                None,
            )
            .expect("valid test config");
            {
                let mut held = agent.sampling_config.borrow_mut();
                held.model = "own".into();
                held.api_key = Some("invented-own-key".into());
            }
            let held = || agent.sampling_config.borrow().api_key.clone();

            let params =
                serde_json::value::to_raw_value(&serde_json::json!({ "key": "invented-key-b" }))
                    .unwrap();
            crate::extensions::auth::handle(
                &agent,
                &acp::ExtRequest::new("fuigo/setApiKey", params.into()),
            )
            .await
            .expect("set the key");
            assert_eq!(
                held().as_deref(),
                Some("invented-own-key"),
                "after setApiKey"
            );

            let meta = serde_json::json!({ "fuigo/apiKey": { "key": "invented-key-c" } });
            acp::Agent::authenticate(
                &agent,
                acp::AuthenticateRequest::new("fuigo.api_key").meta(meta.as_object().cloned()),
            )
            .await
            .expect("authenticate");
            assert_eq!(
                held().as_deref(),
                Some("invented-own-key"),
                "after authenticate"
            );
        })
        .await;
}

/// Which models pay with a key of their own.
#[test]
fn a_model_keeps_its_own_key_only() {
    use crate::agent::config::{Config, EnvKeys, ModelEntry};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _flux = EnvGuard::set("FUIGO_API_KEY", "invented-flux-key");
    let _other = EnvGuard::set("INVENTED_PROVIDER_KEY", "invented-provider-key");
    let endpoints = Config::default().endpoints;
    for (api_key, env_key, own) in [
        (None, None, false),
        (Some("invented-own-key"), None, true),
        (Some("${FUIGO_API_KEY}"), None, false),
        (None, Some("INVENTED_PROVIDER_KEY"), true),
        (None, Some("FUIGO_API_KEY"), false),
        (Some(""), Some("INVENTED_PROVIDER_KEY"), true),
    ] {
        let mut entry = ModelEntry::fallback("m", &endpoints);
        entry.api_key = api_key.map(str::to_owned);
        entry.env_key = env_key.map(EnvKeys::single);
        assert_eq!(entry.keeps_own_key(), own, "{api_key:?} {env_key:?}");
    }
}
