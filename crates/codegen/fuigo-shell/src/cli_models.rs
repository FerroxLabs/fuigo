//! Data APIs for `fuigo models`. Rendering is the client's job.
use crate::agent::config::Config as AgentConfig;
use agent_client_protocol as acp;
use anyhow::Result;
use fuigo_acp_lib::{AcpAgentTx, acp_send};
/// Status for the `fuigo models` banner (the display order is not the sampling priority; see [`AuthStatus::resolve`]).
#[derive(Debug, PartialEq, Eq)]
pub enum AuthStatus {
    ApiKey,
    /// The Flux key saved in `<fuigo_home>/auth.json` (picker or `login --provider flux`), no env var.
    SavedKey,
    /// Auth host from `fuigo_ws_origin` (scheme stripped).
    LoggedIn(String),
    /// Catalog key of the first model with own `api_key`/`env_key`.
    ModelCredentials(String),
    DeploymentKey,
    NotAuthenticated,
}
impl AuthStatus {
    /// Banner status precedence: env key, then session, then BYOK, then deployment, then none.
    ///
    /// Differs from sampling (`resolve_credentials`: BYOK, then session, then env) so a logged-in user sees the login host.
    /// BYOK uses [`crate::agent::auth_method::should_advertise_fuigo_api_key`] so `disable_api_key_auth` is honored.
    pub fn resolve(agent_config: &AgentConfig) -> Self {
        let home = fuigo_dirs::resolve_fuigo_home().unwrap_or_default();
        Self::resolve_in(agent_config, &home)
    }

    /// [`Self::resolve`] against an explicit fuigo home (the saved-key store), so tests need no real home.
    ///
    /// The saved Flux key is a credential source exactly as at runtime (`load_saved_api_key`, which runs at agent
    /// `initialize`) and in `login --status` (`ProviderStatus::collect`): `fuigo models` runs this banner BEFORE the agent
    /// is started, so it must read the store itself or it reports "not authenticated" while the listing works.
    pub fn resolve_in(agent_config: &AgentConfig, home: &std::path::Path) -> Self {
        if crate::agent::auth_method::has_fuigo_api_key_env() {
            return Self::ApiKey;
        }
        if !agent_config.fuigo_com_config.api_key_auth_disabled()
            && crate::auth::read_api_key(home).is_some_and(|k| !k.trim().is_empty())
        {
            return Self::SavedKey;
        }
        if agent_config.create_auth_manager().current().is_some() {
            let backend = crate::auth::backend::ActiveAuthBackend::default();
            let host = crate::auth::backend::AuthBackend::login_host(
                &backend,
                &agent_config.fuigo_com_config,
            );
            // `login_host` reads `fuigo_ws_origin`, which Fuigo ships EMPTY --
            // there is no web-login origin. A session can still exist (external
            // auth provider, OIDC), and reporting "" would render as
            // "Logged in to " with nothing after it. Name the host the
            // credential actually talks to instead.
            let host = if host.is_empty() {
                crate::auth::backend::host_of(&agent_config.endpoints.fuigo_api_base_url)
            } else {
                host
            };
            return Self::LoggedIn(host);
        }
        let models = crate::agent::config::resolve_model_list(agent_config, None);
        if crate::agent::auth_method::should_advertise_fuigo_api_key(
            agent_config.fuigo_com_config.api_key_auth_disabled(),
            models.values(),
        ) && let Some(name) = models
            .iter()
            .find_map(|(name, entry)| entry.has_own_credentials().then(|| name.clone()))
        {
            return Self::ModelCredentials(name);
        }
        if agent_config.endpoints.deployment_key.is_some() {
            return Self::DeploymentKey;
        }
        Self::NotAuthenticated
    }
}
/// Fetch model state (available models and the default) over an ACP channel.
pub async fn list_models(
    acp_tx: &AcpAgentTx,
    client_type: &str,
    client_version: &str,
) -> Result<acp::SessionModelState> {
    let _init: acp::InitializeResponse = acp_send(
        acp::InitializeRequest::new(acp::ProtocolVersion::V1)
            .client_capabilities(
                acp::ClientCapabilities::new()
                    .fs(acp::FileSystemCapabilities::new())
                    .terminal(false),
            )
            .meta(
                serde_json::json!({
                    "clientType": client_type,
                    "clientVersion": client_version,
                })
                .as_object()
                .cloned(),
            ),
        acp_tx,
    )
    .await
    .map_err(|e| anyhow::anyhow!(crate::sampling::error::acp_error_text(&e)))?;
    fetch_model_state(acp_tx).await
}
/// Fetch model state via `fuigo/models/list` over an initialized channel.
pub async fn fetch_model_state(acp_tx: &AcpAgentTx) -> Result<acp::SessionModelState> {
    let params = serde_json::value::to_raw_value(&serde_json::json!({}))?;
    let resp: acp::ExtResponse = acp_send(
        acp::ExtRequest::new("fuigo/models/list", params.into()),
        acp_tx,
    )
    .await
    .map_err(|e| anyhow::anyhow!(crate::sampling::error::acp_error_text(&e)))?;
    parse_models_list_response(resp.0.get())
}
/// Parse an `fuigo/models/list` payload; a handler error wins over a missing result.
fn parse_models_list_response(raw: &str) -> Result<acp::SessionModelState> {
    let parsed: crate::session::ExtMethodResult<acp::SessionModelState> =
        serde_json::from_str(raw)?;
    if let Some(err) = parsed.error {
        anyhow::bail!("models/list failed: {err}");
    }
    parsed
        .result
        .ok_or_else(|| anyhow::anyhow!("models/list response missing result"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::auth_method::{FUIGO_API_KEY_ENV_VAR, LEGACY_FUIGO_API_KEY_ENV_VAR};
    use crate::agent::config::Config;
    use crate::auth::{AuthMode, FuigoAuth};
    use fuigo_test_support::EnvGuard;
    use serial_test::serial;
    /// Fuigo has no web-login origin, so `AuthStatus::resolve` falls back to
    /// naming the inference gateway -- the host the session credential is
    /// actually presented to.
    const EXPECTED_LOGIN_HOST: &str = "api.fluxrouter.ai/v1";
    /// A session the compiled-in backend recognises as its own, which `AuthBackend::owns` requires.
    fn session_credential() -> FuigoAuth {
        FuigoAuth {
            key: "session-token".into(),
            auth_mode: AuthMode::WebLogin,
            ..FuigoAuth::test_default()
        }
    }
    /// Isolate process-global auth sources that `AuthStatus::resolve` consults.
    /// Uses `FUIGO_AUTH_PATH` (not `FUIGO_HOME`) so a OnceLock-cached real home with `auth.json` cannot leak into these tests.
    fn isolate_auth_sources() -> (tempfile::TempDir, [EnvGuard; 7]) {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("no-auth.json");
        let guards = [
            EnvGuard::unset(FUIGO_API_KEY_ENV_VAR),
            EnvGuard::unset(LEGACY_FUIGO_API_KEY_ENV_VAR),
            EnvGuard::unset("FUIGO_AUTH"),
            EnvGuard::set("FUIGO_AUTH_PATH", auth_path.to_str().unwrap()),
            EnvGuard::unset("FUIGO_DEPLOYMENT_KEY"),
            EnvGuard::unset("FUIGO_WS_ORIGIN"),
            EnvGuard::unset("FUIGO_DISABLE_API_KEY_AUTH"),
        ];
        (dir, guards)
    }
    fn byok_and_deployment_toml(model_id: &str) -> String {
        format!(
            r#"
            [endpoints]
            deployment_key = "deploy-key"

            [model."{model_id}"]
            model = "{model_id}"
            api_key = "sk\u002dbyok"
            "#
        )
    }
    fn config_from_toml(toml_src: &str) -> Config {
        let toml: toml::Value = toml::from_str(toml_src).unwrap();
        Config::new_from_toml_cfg(&toml).expect("config should parse")
    }
    /// The guard must refuse a `FUIGO_AUTH_PATH` write made in the shared test process (this test is not rerun in a child).
    #[test]
    fn auth_path_write_in_the_shared_process_is_refused() {
        let before = std::env::var_os("FUIGO_AUTH_PATH");
        let refused =
            std::panic::catch_unwind(|| EnvGuard::set("FUIGO_AUTH_PATH", "/nonexistent/auth.json"));
        assert!(
            refused.is_err(),
            "EnvGuard::set(FUIGO_AUTH_PATH) must panic outside a process of its own"
        );
        let refused = std::panic::catch_unwind(|| EnvGuard::unset("FUIGO_AUTH_PATH"));
        assert!(
            refused.is_err(),
            "EnvGuard::unset(FUIGO_AUTH_PATH) must panic outside a process of its own"
        );
        assert_eq!(
            std::env::var_os("FUIGO_AUTH_PATH"),
            before,
            "a refused guard must not touch the environment"
        );
    }
    #[test]
    #[serial]
    fn resolve_api_key_env() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "fuigo-test-key");
        assert_eq!(AuthStatus::resolve(&Config::default()), AuthStatus::ApiKey);
    }
    #[test]
    #[serial]
    fn resolve_saved_key_only() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let home = tempfile::tempdir().unwrap();
        crate::auth::store_api_key(home.path(), "saved-key").unwrap();
        assert_eq!(
            AuthStatus::resolve_in(&Config::default(), home.path()),
            AuthStatus::SavedKey
        );
        // An env key outranks it, as at runtime.
        let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "fuigo-test-key");
        assert_eq!(
            AuthStatus::resolve_in(&Config::default(), home.path()),
            AuthStatus::ApiKey
        );
    }

    #[test]
    #[serial]
    fn resolve_empty_store_is_not_authenticated() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            AuthStatus::resolve_in(&Config::default(), home.path()),
            AuthStatus::NotAuthenticated
        );
    }

    #[test]
    #[serial]
    fn resolve_legacy_api_key_env() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let _key = EnvGuard::set(LEGACY_FUIGO_API_KEY_ENV_VAR, "legacy-key");
        assert_eq!(AuthStatus::resolve(&Config::default()), AuthStatus::ApiKey);
    }
    #[test]
    #[serial]
    fn resolve_oauth_session() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let json = serde_json::to_string(&session_credential()).unwrap();
        let _auth = EnvGuard::set("FUIGO_AUTH", &json);
        assert_eq!(
            AuthStatus::resolve(&Config::default()),
            AuthStatus::LoggedIn(EXPECTED_LOGIN_HOST.to_owned())
        );
    }
    #[test]
    #[serial]
    fn resolve_model_api_key_byok() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            api_key = "sk\u002dbyok-inline"
            "#
        ));
        assert_eq!(
            AuthStatus::resolve(&cfg),
            AuthStatus::ModelCredentials(dm.to_owned())
        );
    }
    #[test]
    #[serial]
    fn resolve_model_env_key_byok() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        const TEST_ENV: &str = "TEST_AUTH_STATUS_BYOK_ENV_KEY";
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            env_key = "{TEST_ENV}"
            "#
        ));
        {
            let _unset = EnvGuard::unset(TEST_ENV);
            assert_eq!(AuthStatus::resolve(&cfg), AuthStatus::NotAuthenticated);
        }
        {
            let _set = EnvGuard::set(TEST_ENV, "secret-token");
            assert_eq!(
                AuthStatus::resolve(&cfg),
                AuthStatus::ModelCredentials(dm.to_owned())
            );
        }
    }
    #[test]
    #[serial]
    fn resolve_deployment_key() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let mut cfg = Config::default();
        cfg.endpoints.deployment_key = Some("deploy-key".into());
        assert_eq!(AuthStatus::resolve(&cfg), AuthStatus::DeploymentKey);
    }
    #[test]
    fn models_list_response_round_trips() {
        let state = acp::SessionModelState::new(
            acp::ModelId::new("grok-4"),
            vec![acp::ModelInfo::new(acp::ModelId::new("grok-4"), "Grok 4")],
        );
        let ok = crate::session::ExtMethodResult::success(state)
            .to_ext_response()
            .unwrap();
        let parsed = parse_models_list_response(ok.0.get()).unwrap();
        assert_eq!(parsed.current_model_id.0.as_ref(), "grok-4");
        assert_eq!(parsed.available_models.len(), 1);
        let err = crate::session::ExtMethodResult::<acp::SessionModelState>::failure("boom")
            .to_ext_response()
            .unwrap();
        let msg = parse_models_list_response(err.0.get())
            .unwrap_err()
            .to_string();
        assert!(msg.contains("boom"), "{msg}");
    }
    #[test]
    #[serial]
    fn resolve_not_authenticated() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        assert_eq!(
            AuthStatus::resolve(&Config::default()),
            AuthStatus::NotAuthenticated
        );
    }
    #[test]
    #[serial]
    fn resolve_priority_api_key_over_byok_and_deployment() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let _key = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, "fuigo-test-key");
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&byok_and_deployment_toml(dm));
        assert_eq!(AuthStatus::resolve(&cfg), AuthStatus::ApiKey);
    }
    #[test]
    #[serial]
    fn resolve_priority_session_over_byok_and_deployment() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let json = serde_json::to_string(&session_credential()).unwrap();
        let _auth = EnvGuard::set("FUIGO_AUTH", &json);
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&byok_and_deployment_toml(dm));
        assert_eq!(
            AuthStatus::resolve(&cfg),
            AuthStatus::LoggedIn(EXPECTED_LOGIN_HOST.to_owned())
        );
    }
    #[test]
    #[serial]
    fn resolve_priority_byok_over_deployment() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&byok_and_deployment_toml(dm));
        assert_eq!(
            AuthStatus::resolve(&cfg),
            AuthStatus::ModelCredentials(dm.to_owned())
        );
    }
    #[test]
    #[serial]
    fn resolve_disable_api_key_auth_suppresses_byok_banner() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&format!(
            r#"
            [fuigo_com_config]
            disable_api_key_auth = true

            [model."{dm}"]
            model = "{dm}"
            api_key = "sk\u002dbyok"
            "#
        ));
        assert_eq!(AuthStatus::resolve(&cfg), AuthStatus::NotAuthenticated);
    }
    #[test]
    #[serial]
    fn resolve_disable_api_key_auth_falls_through_to_deployment() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let dm = crate::models::default_model();
        let cfg = config_from_toml(&format!(
            r#"
            [fuigo_com_config]
            disable_api_key_auth = true

            [endpoints]
            deployment_key = "deploy-key"

            [model."{dm}"]
            model = "{dm}"
            api_key = "sk\u002dbyok"
            "#
        ));
        assert_eq!(AuthStatus::resolve(&cfg), AuthStatus::DeploymentKey);
    }
    #[test]
    #[serial]
    fn resolve_model_credentials_uses_first_catalog_key() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let (_dir, _g) = isolate_auth_sources();
        let cfg = config_from_toml(
            r#"
            [model."my-openai"]
            model = "gpt-4o"
            api_key = "sk\u002dfirst"

            [model."my-anthropic"]
            model = "claude"
            api_key = "sk\u002dsecond"
            "#,
        );
        assert_eq!(
            AuthStatus::resolve(&cfg),
            AuthStatus::ModelCredentials("my-openai".to_owned())
        );
    }
}
