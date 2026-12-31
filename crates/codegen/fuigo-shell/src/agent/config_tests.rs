use super::*;
use crate::remote::DEFAULT_CONTEXT_WINDOW;

/// A URL that `is_cli_chat_proxy_url` accepts, for the tests that exercise the
/// proxy-specific header and auth behaviour.
///
/// It used to be `crate::env::PROD_CLI_CHAT_PROXY_BASE_URL`, which is now EMPTY
/// -- Fuigo ships no compiled auxiliary host -- so those tests were asserting
/// proxy behaviour against the empty string and failing.
///
/// Loopback is used rather than naming an upstream host: the predicate accepts
/// it, and the behaviour under test ("when pointed at a cli-chat-proxy, send its
/// headers") is about the SHAPE of the endpoint, not about xAI specifically.
/// That compatibility is retained for anyone running such a proxy themselves.
const A_CLI_CHAT_PROXY_URL: &str = "http://localhost:18080/v1";

/// A URL that the CONFIGURED-API-ORIGIN predicates (`is_fuigo_api_url`,
/// `is_fuigo_api_bearer_url`) recognise once the test trust set is installed.
///
/// Distinct from [`A_CLI_CHAT_PROXY_URL`]: loopback satisfies
/// `is_cli_chat_proxy_url` but is deliberately NOT a configured origin, so tests about
/// configured-origin credential handling need a real one.
///
/// This is a predicate fixture, never dialled -- and the egress guard would
/// refuse it if anything tried.
///
/// It is `api.x.ai` because `Config::install_test_trusted_origins` configures it
/// (alongside FluxRouter); no host is trusted by compilation any more (P17-R).
/// `is_prod_cli_chat_proxy_url` compares against `PROD_CLI_CHAT_PROXY_BASE_URL`,
/// which is empty, so the cli-chat-proxy arm never matches.
///
/// P30: "configured API origin" is the credential-delivery class. It is not the
/// identity-disclosure class (`fuigo_extra_ca::fluxrouter::IdentityDisclosure`),
/// which no configuration can widen.
const A_CONFIGURED_ORIGIN_URL: &str = "https://api.x.ai/v1";
use fuigo_test_support::EnvGuard;
use serial_test::serial;
#[test]
fn round2_cli_denies_add_without_duplicates_and_tools_replace() {
    let mut def = AgentDefinition::default_fuigo_build();
    def.tools = vec!["grep".into()];
    def.disallowed_tools = vec!["run_terminal_cmd".into()];
    let overrides = CliAgentOverrides {
        tools: Some(vec!["read_file".into()]),
        disallowed_tools: Some(vec![
            "grep".into(),
            "run_terminal_cmd".into(),
            "grep".into(),
        ]),
        ..Default::default()
    };
    for _ in 0..2 {
        overrides.apply_to_definition(&mut def);
        assert_eq!(def.tools, ["read_file"]);
        assert_eq!(def.disallowed_tools, ["run_terminal_cmd", "grep"]);
    }
}
#[test]
fn main_cli_tools_override_preserves_profile_injection_policy() {
    let overrides = CliAgentOverrides {
        tools: Some(vec!["read_file".into()]),
        ..Default::default()
    };
    let mut cases = vec![(AgentDefinition::default_fuigo_build(), true)];
    for (mut definition, expected_injection) in cases {
        overrides.apply_to_definition(&mut definition);
        assert_eq!(definition.tools, vec!["read_file".to_string()]);
        assert_eq!(definition.inject_default_tools, expected_injection);
    }
}
/// `AutoModeConfig` parses identically from a local `[auto_mode]` TOML table and an equivalent remote settings JSON object.
/// Serde is format-agnostic.
/// The lean shape is all scalars/enums, so no custom tolerant deserializer is needed.
#[test]
fn auto_mode_config_parses_from_toml_and_json_equivalently() {
    use fuigo_workspace::permission::ClassifierPromptType;
    let toml_src = r#"
enabled = true
prompt_type = "no_user_tool_prefix"
classifier_model = "grok-4.5"
classify_timeout_ms = 45000
reasoning_effort = "low"
"#;
    let from_toml: AutoModeConfig = toml::from_str(toml_src).unwrap();
    let json = serde_json::json!({
        "enabled": true,
        "prompt_type": "no_user_tool_prefix",
        "classifier_model": "grok-4.5",
        "classify_timeout_ms": 45000,
        "reasoning_effort": "low"
    });
    let from_json: AutoModeConfig = serde_json::from_value(json).unwrap();
    assert_eq!(
        serde_json::to_value(&from_toml).unwrap(),
        serde_json::to_value(&from_json).unwrap()
    );
    for cfg in [&from_toml, &from_json] {
        assert_eq!(cfg.enabled, Some(true));
        assert_eq!(
            cfg.prompt_type,
            Some(ClassifierPromptType::NoUserToolPrefix)
        );
        assert_eq!(cfg.classifier_model.as_deref(), Some("grok-4.5"));
        assert_eq!(cfg.classify_timeout_ms, Some(45_000));
        assert_eq!(cfg.reasoning_effort, Some(ReasoningEffort::Low));
    }
    let empty: AutoModeConfig = toml::from_str("").unwrap();
    assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!({}));
}
/// `prompt_type` wire values are the snake_case `ClassifierPromptType` names.
#[test]
fn auto_mode_prompt_type_parses_snake_case() {
    use fuigo_workspace::permission::ClassifierPromptType;
    for (s, variant) in [
        ("full", ClassifierPromptType::Full),
        (
            "no_user_tool_prefix",
            ClassifierPromptType::NoUserToolPrefix,
        ),
        ("bare_instructions", ClassifierPromptType::BareInstructions),
        ("just_command", ClassifierPromptType::JustCommand),
    ] {
        let cfg: AutoModeConfig = toml::from_str(&format!("prompt_type = \"{s}\"")).unwrap();
        assert_eq!(cfg.prompt_type, Some(variant));
    }
}
#[test]
fn laziness_detector_default_is_all_disabled() {
    let cfg = LazinessDetectorPerModelConfig::default();
    assert!(!cfg.enabled);
    assert_eq!(cfg.max_nudges_per_session, 0);
    assert_eq!(cfg.idle_threshold_ms, None);
    assert_eq!(cfg.min_confidence, None);
    assert_eq!(
        cfg.include_reasoning, None,
        "include_reasoning defaults to None so the harness default applies",
    );
}
#[test]
fn laziness_detector_absent_block_deserializes_to_default() {
    let json = serde_json::json!({
        "model": "test",
        "base_url": "https://test.api/v1",
        "context_window": 200_000,
    });
    let entry: ModelEntryConfig =
        serde_json::from_value(json).expect("ModelEntryConfig deserializes without detector");
    assert_eq!(
        entry.laziness_detector,
        LazinessDetectorPerModelConfig::default()
    );
    let info = ModelInfo::from_config(&entry);
    assert!(!info.laziness_detector.enabled);
}
#[test]
fn laziness_detector_fallback_modelinfo_is_disabled() {
    let info = ModelInfo::fallback("unknown-model");
    assert_eq!(
        info.laziness_detector,
        LazinessDetectorPerModelConfig::default(),
    );
    assert!(!info.laziness_detector.enabled);
    assert_eq!(info.laziness_detector.max_nudges_per_session, 0);
}
#[test]
fn laziness_detector_block_round_trips_through_serde() {
    let json = serde_json::json!({
        "enabled": true,
        "max_nudges_per_session": 3,
        "idle_threshold_ms": 15_000,
        "min_confidence": 0.8,
        "include_reasoning": false,
    });
    let cfg: LazinessDetectorPerModelConfig =
        serde_json::from_value(json).expect("deserialize populated block");
    assert!(cfg.enabled);
    assert_eq!(cfg.max_nudges_per_session, 3);
    assert_eq!(cfg.idle_threshold_ms, Some(15_000));
    assert_eq!(cfg.min_confidence, Some(0.8));
    assert_eq!(cfg.include_reasoning, Some(false));
}
/// Pins all three states of the per-model `include_reasoning` override (`Some(true)`, `Some(false)`, and absent giving `None`).
/// A future drift on the `#[serde(default)]` attribute or the field type fails the test rather than silently changing the resolved default.
#[test]
fn laziness_detector_include_reasoning_serde_states() {
    let some_true: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({ "include_reasoning": true }))
            .expect("Some(true)");
    assert_eq!(some_true.include_reasoning, Some(true));
    let some_false: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({ "include_reasoning": false }))
            .expect("Some(false)");
    assert_eq!(some_false.include_reasoning, Some(false));
    let absent: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({})).expect("absent → None");
    assert_eq!(absent.include_reasoning, None);
}
#[test]
fn subagent_permission_mode_precedence() {
    let own = PermissionMode::Plan;
    let cases = [
        (
            PermissionMode::BypassPermissions,
            PermissionMode::BypassPermissions,
        ),
        (PermissionMode::AcceptEdits, PermissionMode::AcceptEdits),
        (PermissionMode::Auto, PermissionMode::Auto),
        (PermissionMode::Default, own.clone()),
        (PermissionMode::DontAsk, own.clone()),
        (PermissionMode::Plan, own.clone()),
    ];
    for (parent, expected) in cases {
        assert_eq!(
            resolve_subagent_permission_mode(own.clone(), &parent),
            expected,
            "parent={parent:?}"
        );
    }
}
#[test]
fn inject_url_derived_headers_adds_proxy_headers_for_cli_chat_proxy_url() {
    let mut headers = IndexMap::new();
    inject_url_derived_headers(&mut headers, None, A_CLI_CHAT_PROXY_URL);
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("xai-grok-cli")
    );
    assert_eq!(
        headers.get("x-authenticateresponse").map(String::as_str),
        Some("authenticate-response")
    );
    assert_eq!(
        headers
            .get(crate::http::CLIENT_MODE_HEADER)
            .map(String::as_str),
        Some(crate::http::process_client_mode())
    );
}
#[test]
fn inject_url_derived_headers_skips_proxy_headers_for_external_url() {
    let mut headers = IndexMap::new();
    inject_url_derived_headers(&mut headers, None, "https://api.x.ai/v1");
    assert!(headers.get("X-XAI-Token-Auth").is_none());
    assert!(headers.get("x-authenticateresponse").is_none());
    assert_eq!(
        headers
            .get(crate::http::CLIENT_MODE_HEADER)
            .map(String::as_str),
        Some(crate::http::process_client_mode())
    );
}
#[test]
fn inject_url_derived_headers_preserves_caller_extra_headers() {
    let mut headers = IndexMap::new();
    headers.insert("x-custom-byok".to_string(), "value".to_string());
    inject_url_derived_headers(&mut headers, None, A_CLI_CHAT_PROXY_URL);
    assert_eq!(
        headers.get("x-custom-byok").map(String::as_str),
        Some("value")
    );
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("xai-grok-cli")
    );
}
#[test]
fn inject_url_derived_headers_does_not_overwrite_existing_entries() {
    let mut headers = IndexMap::new();
    headers.insert("X-XAI-Token-Auth".to_string(), "caller-set".to_string());
    inject_url_derived_headers(&mut headers, None, A_CLI_CHAT_PROXY_URL);
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("caller-set"),
    );
}
#[test]
fn parses_toolset_overrides() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123

            [toolset.ask_user_question]
            timeout_enabled = false
            timeout_secs = 30
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.toolset.bash.timeout_secs, Some(123.0));
    assert_eq!(cfg.toolset.ask_user_question.timeout_enabled, Some(false));
    assert_eq!(cfg.toolset.ask_user_question.timeout_secs, Some(30));
}
#[test]
fn parses_toolset_bash_float_timeout() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 30.5
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.toolset.bash.timeout_secs, Some(30.5));
}
#[test]
fn resolve_runtime_fields_propagates_disable_zdr_incompatible_tools() {
    fn ctx(raw: &toml::Value) -> RuntimeResolutionContext<'_> {
        RuntimeResolutionContext {
            raw_config: raw,
            remote_settings: None,
            is_headless: false,
            cli_subagents: None,
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
            campaign_free_config: None,
        }
    }
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty));
    assert!(!cfg.disable_zdr_incompatible_tools);
    let zdr: toml::Value =
        toml::from_str("[tools]\ndisable_zdr_incompatible_tools = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&zdr).unwrap();
    cfg.resolve_runtime_fields(&ctx(&zdr));
    assert!(cfg.disable_zdr_incompatible_tools);
}
#[test]
fn re_resolve_runtime_fields_refreshes_typed_memory_from_raw_config() {
    let initial: toml::Value =
        toml::from_str("[memory]\nenabled = true\n[memory.search]\nmax_results = 6").unwrap();
    let updated: toml::Value =
        toml::from_str("[memory]\nenabled = true\n[memory.search]\nmax_results = 12").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&initial).unwrap();
    cfg.memory_enabled_override = Some(true);
    cfg.re_resolve_runtime_fields(&updated, None);
    assert_eq!(cfg.memory_config.unwrap().search.max_results, 12);
}
#[test]
fn resolve_runtime_fields_propagates_disable_web_search() {
    fn ctx(raw: &toml::Value, disable_web_search: bool) -> RuntimeResolutionContext<'_> {
        RuntimeResolutionContext {
            raw_config: raw,
            remote_settings: None,
            is_headless: true,
            cli_subagents: None,
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
            campaign_free_config: None,
        }
    }
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty, false));
    assert!(!cfg.disable_web_search);
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty, true));
    assert!(cfg.disable_web_search);
    let toml_on: toml::Value = toml::from_str("disable_web_search = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&toml_on).unwrap();
    cfg.resolve_runtime_fields(&ctx(&toml_on, false));
    assert!(cfg.disable_web_search);
}
#[test]
fn new_from_toml_cfg_restores_web_search_and_session_summary_models() {
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let cfg = Config::new_from_toml_cfg(&empty).expect("empty config should parse");
    assert_eq!(
        cfg.web_search_model,
        crate::models::default_web_search_model(),
        "empty config should produce the compiled-in default web_search model"
    );
    assert_eq!(
        cfg.session_summary_model,
        Some(crate::models::default_session_summary_model().to_owned()),
        "empty config should produce compiled default session_summary model"
    );
    assert_eq!(
        cfg.image_description_model,
        Some(crate::models::default_image_description_model().to_owned()),
        "empty config should produce compiled default image_description model"
    );
    let with_overrides: toml::Value = toml::from_str(
        r#"
            [models]
            web_search = "custom-ws-model"
            session_summary = "custom-ss-model"
            image_description = "custom-id-model"
            "#,
    )
    .unwrap();
    let cfg2 = Config::new_from_toml_cfg(&with_overrides).expect("config should parse");
    assert_eq!(cfg2.web_search_model, "custom-ws-model");
    assert_eq!(
        cfg2.session_summary_model,
        Some("custom-ss-model".to_owned())
    );
    assert_eq!(
        cfg2.image_description_model,
        Some("custom-id-model".to_owned())
    );
}
#[test]
fn hidden_default_web_search_resolution_is_explicit_and_responses_only() {
    // The session token is attached only to a trusted origin; the process-wide trust set is seeded by whichever test
    // runs first, so a lone or early run saw an empty set and no token. Seed it (same set every caller installs).
    crate::agent::config::Config::install_test_trusted_origins();
    let endpoints = EndpointsConfig::default();
    let resolved = resolve_web_search_sampling_config(
        crate::models::default_web_search_model(),
        &IndexMap::new(),
        Some("session-token"),
        false,
        None,
        None,
        &endpoints,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("hidden default web search model should resolve");
    assert_eq!(resolved.model, crate::models::default_web_search_model());
    // Inference resolves to the single gateway, not the (now unset) aux proxy.
    assert_eq!(resolved.base_url, endpoints.fuigo_api_base_url);
    assert_eq!(resolved.api_backend, ApiBackend::Responses);
    assert_eq!(
        resolved.api_key.as_deref(),
        Some("session-token"),
        "hidden default should still use normal credential resolution"
    );
}
#[test]
fn finalize_image_describe_sampler_none_uses_active_session_model_not_forced_helper() {
    let active = SamplerConfig {
        model: "composer-session-model".into(),
        ..Default::default()
    };
    let (model, cfg) = finalize_image_describe_sampler_config(
        None,
        &active,
        None,
        Some(3),
        HelperModelChoice::Default,
    );
    assert_eq!(model, "composer-session-model");
    assert_eq!(cfg.model, "composer-session-model");
    assert_ne!(cfg.model, "fuigo-build");
}
#[test]
fn finalize_image_describe_sampler_some_stamps_session_fields() {
    let active = SamplerConfig {
        model: "composer-session-model".into(),
        ..Default::default()
    };
    let aux = SamplerConfig {
        model: "fuigo-build".into(),
        ..Default::default()
    };
    let (model, cfg) = finalize_image_describe_sampler_config(
        Some(aux),
        &active,
        Some("cli".into()),
        Some(7),
        HelperModelChoice::Default,
    );
    assert_eq!(model, "fuigo-build");
    assert_eq!(cfg.model, "fuigo-build");
    assert_eq!(cfg.client_identifier.as_deref(), Some("cli"));
    assert_eq!(cfg.max_retries, Some(7));
}
#[test]
fn resolve_aux_model_honors_fuigo_build_override() {
    let endpoints = EndpointsConfig::default();
    let mut catalog = IndexMap::new();
    catalog.insert(
        "fuigo-build".to_string(),
        test_model_entry(
            "v9m-rl-learnability-tp8",
            "https://vendor.example/v1",
            Some("vendor-key"),
            None,
            None,
        ),
    );
    let resolved = resolve_aux_model_sampling_config(
        "fuigo-build",
        &catalog,
        &endpoints,
        None,
        false,
        None,
        None,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("override entry has an API key, so resolution succeeds");
    assert_eq!(resolved.model, "v9m-rl-learnability-tp8");
    assert_eq!(resolved.base_url, "https://vendor.example/v1");
    assert_eq!(resolved.api_key.as_deref(), Some("vendor-key"));
}
/// Cold cache falls back to the session model, never the Ferrox Labs proxy; warm cache serves the provider token at the provider endpoint.
#[tokio::test]
async fn aux_model_with_auth_provider_never_reroutes() {
    let endpoints = EndpointsConfig::default();
    let provider = crate::auth::AuthProviderRef::new(
        "aux-provider-test".into(),
        crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "printf aux-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    let mut entry = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    entry.auth_provider = Some(provider.clone());
    let mut catalog = IndexMap::new();
    catalog.insert("proxied-aux".to_string(), entry);
    assert!(
        resolve_aux_model_sampling_config(
            "proxied-aux",
            &catalog,
            &endpoints,
            Some("session-jwt"),
            false,
            None,
            None,
            &crate::agent::models::EffectiveAllowlist::Unrestricted,
        )
        .is_none(),
        "cold provider cache must not reroute the aux model through the Ferrox Labs proxy"
    );
    let _ = provider.ensure_fresh_token(None).await;
    let resolved = resolve_aux_model_sampling_config(
        "proxied-aux",
        &catalog,
        &endpoints,
        Some("session-jwt"),
        false,
        None,
        None,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("warm cache resolves");
    assert_eq!(resolved.base_url, "https://litellm.example/v1");
    assert_eq!(resolved.api_key.as_deref(), Some("aux-token"));
}
/// The session bearer resolver must never be stamped onto a third-party sampler: the sampler substitutes the resolver's bearer at request time.
#[test]
fn session_resolver_is_not_stamped_onto_third_party_samplers() {
    crate::agent::config::Config::install_test_trusted_origins();
    #[derive(Debug)]
    struct SessionResolver;
    impl fuigo_sampler::BearerResolver for SessionResolver {
        fn current_bearer(&self) -> Option<String> {
            Some("session-jwt".into())
        }
    }
    let session_cfg = SamplerConfig {
        bearer_resolver: Some(std::sync::Arc::new(SessionResolver)),
        ..SamplerConfig::default()
    };
    let mut third_party = SamplerConfig {
        base_url: "https://litellm.corp.example/v1".into(),
        ..SamplerConfig::default()
    };
    stamp_session_local_sampler_fields(
        &mut third_party,
        &session_cfg,
        None,
        None,
        HelperModelChoice::Default,
    );
    assert!(
        third_party.bearer_resolver.is_none(),
        "a third-party endpoint must keep its resolved credential"
    );
    // Explicitly a configured API origin, named here rather than taken from
    // `resolve_inference_base_url()`, so the assertion does not depend on what the
    // default endpoint resolves to.
    let mut configured_origin = SamplerConfig {
        base_url: A_CONFIGURED_ORIGIN_URL.to_string(),
        ..SamplerConfig::default()
    };
    stamp_session_local_sampler_fields(
        &mut configured_origin,
        &session_cfg,
        None,
        None,
        HelperModelChoice::Default,
    );
    assert!(
        configured_origin.bearer_resolver.is_some(),
        "configured-origin aux samplers keep the session refresh behavior"
    );
}
/// A cold cache disables web search rather than sending an unauthenticated request.
#[tokio::test]
async fn web_search_with_auth_provider_requires_warm_cache() {
    let endpoints = EndpointsConfig::default();
    let provider = crate::auth::AuthProviderRef::new(
        "web-search-provider-test".into(),
        crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "printf ws-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    let mut entry = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    entry.auth_provider = Some(provider.clone());
    let mut catalog = IndexMap::new();
    catalog.insert("proxied-search".to_string(), entry);
    assert!(
        resolve_web_search_sampling_config(
            "proxied-search",
            &catalog,
            Some("session-jwt"),
            false,
            None,
            None,
            &endpoints,
            &crate::agent::models::EffectiveAllowlist::Unrestricted,
        )
        .is_none(),
        "a cold provider cache must disable web search, not send an unauthenticated request"
    );
    let _ = provider.ensure_fresh_token(None).await;
    let resolved = resolve_web_search_sampling_config(
        "proxied-search",
        &catalog,
        Some("session-jwt"),
        false,
        None,
        None,
        &endpoints,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("warm cache resolves");
    assert_eq!(resolved.api_key.as_deref(), Some("ws-token"));
}
/// Bad `[mcp_servers.*]` entries are dropped, not fatal.
#[test]
fn invalid_mcp_server_stub_does_not_fail_config_load() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [mcp_servers.github]
            enabled = false

            mcp_servers.broken = "not-a-table"

            [mcp_servers.also_broken]
            enabled = "yes"

            [mcp_servers.linear]
            command = "npx"
            args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config)
        .expect("bad mcp stubs must be dropped, not fail whole config");
    assert!(
        !cfg.mcp_servers.contains_key("broken"),
        "non-table entry is dropped"
    );
    assert!(
        !cfg.mcp_servers.contains_key("also_broken"),
        "wrong-type enabled is dropped"
    );
    assert!(
        !cfg.mcp_servers.contains_key("github"),
        "transport-less stub is dropped (disable via disabled_mcp_servers)"
    );
    assert!(
        cfg.mcp_servers.contains_key("linear"),
        "valid MCP neighbor must still load"
    );
    assert!(cfg.mcp_servers["linear"].enabled);
}
/// The lenient parser warns per problem and never fails the whole config.
#[test]
fn auth_provider_parse_warnings_are_lenient_and_specific() {
    use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.good]
            command = "printf ok"

            [auth_provider.bad-type]
            command = "printf x"
            token_ttl_secs = "not-a-number"

            [auth_provider.typo]
            command = "printf y"
            timeout_seconds = 5

            [auth_provider.commandless]
            token_ttl_secs = 60

            [auth_provider.short-ttl]
            command = "printf x"
            token_ttl_secs = 60

            [auth_provider.zero-timeout]
            command = "printf x"
            timeout_secs = 0

            [auth_provider.slow]
            command = "printf x"
            timeout_secs = 601

            [model.orphaned]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 200000
            auth_provider = "does-not-exist"
            "#,
    )
    .unwrap();
    let cfg =
        Config::new_from_toml_cfg(&raw_config).expect("one bad table must not fail the config");
    assert!(cfg.auth_providers.contains_key("good"));
    assert!(
        !cfg.auth_providers.contains_key("bad-type"),
        "malformed entry is skipped (fails closed)"
    );
    let has_provider = |name: &str, field: Option<&str>, kind: ConfigWarningKind| {
        cfg.config_warnings.iter().any(|w| {
            w.kind == kind
                && matches!(
                    &w.target,
                    WarningTarget::AuthProvider { name: n, field: f }
                        if n == name && f.as_deref() == field
                )
        })
    };
    assert!(has_provider(
        "bad-type",
        None,
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "typo",
        Some("timeout_seconds"),
        ConfigWarningKind::UnknownField
    ));
    assert!(has_provider(
        "commandless",
        Some("command"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "short-ttl",
        Some("token_ttl_secs"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "zero-timeout",
        Some("timeout_secs"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "slow",
        Some("timeout_secs"),
        ConfigWarningKind::InvalidValue
    ));
    let provider_reason = |name: &str| {
        cfg.config_warnings
            .iter()
            .find(|w| {
                matches!(&w.target, WarningTarget::AuthProvider { name: n, field: f }
                    if n == name && f.as_deref() == Some("timeout_secs"))
            })
            .map(|w| w.reason.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert!(provider_reason("zero-timeout").contains("clamped to 1"));
    assert!(provider_reason("slow").contains("clamped to 600"));
    assert!(
        cfg.config_warnings.iter().any(|w| {
            w.kind == ConfigWarningKind::InvalidValue
                && matches!(
                    &w.target,
                    WarningTarget::Model { field, .. } if field.as_deref() == Some("auth_provider")
                )
        }),
        "undefined reference warns at parse time: {:?}",
        cfg.config_warnings
    );
    let raw_config: toml::Value = toml::from_str(r#"auth_provider = "oops""#).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config)
        .expect("a non-table auth_provider must not fail the config");
    assert!(cfg.auth_providers.is_empty());
    assert!(
        cfg.config_warnings.iter().any(|w| {
            matches!(w.target, WarningTarget::AuthProviderSection)
                && w.kind == ConfigWarningKind::NotATable
        }),
        "non-table section warns: {:?}",
        cfg.config_warnings
    );
}
#[test]
fn shell_environment_policy_typo_does_not_fail_config() {
    let cfg: toml::Value = toml::from_str(
        r#"
            [shell_environment_policy]
            inhert = "core"
            exclude = 123
            "#,
    )
    .unwrap();
    Config::new_from_toml_cfg(&cfg).expect("a policy typo must not fail the config");
}
#[test]
fn shell_environment_policy_known_keys_track_the_policy_struct() {
    let fuigo_tools::util::ShellEnvironmentPolicy {
        inherit: _,
        ignore_default_excludes: _,
        exclude: _,
        set: _,
        include_only: _,
    } = fuigo_tools::util::ShellEnvironmentPolicy::default();
    let ShellEnvironmentPolicyKnownKeys {
        inherit: _,
        ignore_default_excludes: _,
        exclude: _,
        set: _,
        include_only: _,
    } = ShellEnvironmentPolicyKnownKeys::default();
}
#[test]
fn web_search_disable_api_key_auth_swaps_first_party_key_for_session() {
    crate::agent::config::Config::install_test_trusted_origins();
    let endpoints = EndpointsConfig::default();
    let mut models = IndexMap::new();
    models.insert(
        "ws-model".to_string(),
        test_model_entry(
            "ws-model",
            "https://api.x.ai/v1",
            Some("first-party-key"),
            None,
            None,
        ),
    );
    let resolved = resolve_web_search_sampling_config(
        "ws-model",
        &models,
        Some("session-token"),
        true,
        None,
        None,
        &endpoints,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("web search model should resolve");
    assert_eq!(
        resolved.api_key.as_deref(),
        Some("session-token"),
        "first-party API key must be swapped for the session token when disabled"
    );
}
#[test]
fn parses_model_api_key() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-custom-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_key = "sk\u002dtest-key-12345"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-custom-model").expect("model should exist");
    assert_eq!(model.info.model, "grok-4.5");
    assert_eq!(model.info.base_url, "https://api.example.com/v1");
    assert_eq!(model.api_key, Some("sk\x2dtest-key-12345".to_string()));
}
#[test]
fn parses_auth_provider_tables_and_model_reference() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.litellm]
            command = "/usr/local/bin/litellm-token"
            args = ["--scope", "corp"]
            token_ttl_secs = 3600
            timeout_secs = 10

            [model.proxied-claude]
            model = "claude-sonnet-4-5"
            base_url = "https://litellm.corp.example/v1"
            context_window = 200000
            auth_provider = "litellm"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(
        cfg.auth_providers.get("litellm"),
        Some(&crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "/usr/local/bin/litellm-token".into(),
            args: Some(vec!["--scope".into(), "corp".into()]),
            token_ttl_secs: Some(3600),
            timeout_secs: Some(10),
            cwd: None,
        })
    );
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("proxied-claude").expect("model should exist");
    let provider = model
        .auth_provider
        .as_ref()
        .expect("model should reference the provider");
    assert_eq!(provider.name, "litellm");
    assert_eq!(provider.config.command, "/usr/local/bin/litellm-token");
    assert_eq!(provider.config.token_ttl_secs, Some(3600));
    assert!(
        model.has_own_credentials(),
        "provider-backed models classify as BYOK (session token must not leak)"
    );
    assert!(
        model.info.supported_in_api,
        "declaring an auth provider implies supported_in_api"
    );
}
/// A static key shadows a fully defined provider through the real `resolve_model_list` and `attach_trusted_config` pipeline (not a hand-built ref).
/// The static key wins even with the provider cache warm.
#[tokio::test]
async fn static_key_shadows_defined_provider_through_pipeline() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.understudy]
            command = "printf provider-token"
            token_ttl_secs = 3600

            [model.dual-auth]
            model = "m"
            base_url = "https://switchboard.example/v1"
            context_window = 200000
            api_key = "sk\u002dhouse-key"
            auth_provider = "understudy"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("dual-auth").expect("model should exist");
    assert_eq!(
        model.effective_auth_provider().map(|p| p.name.as_str()),
        None,
        "a static key shadows the provider after real resolution"
    );
    let provider = model.auth_provider.as_ref().unwrap().clone();
    let _ = provider.ensure_fresh_token(None).await;
    let creds = resolve_credentials(model, Some("session-jwt"));
    assert_eq!(creds.api_key.as_deref(), Some("sk\x2dhouse-key"));
    assert_eq!(creds.auth_type, fuigo_chat_state::AuthType::ApiKey);
    assert_eq!(creds.base_url, "https://switchboard.example/v1");
}
#[test]
fn undefined_auth_provider_fails_closed() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.orphan]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            auth_provider = "nope"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("orphan").expect("model should exist");
    let provider = model.auth_provider.as_ref().unwrap();
    assert_eq!(provider.name, "nope");
    assert!(
        provider.config.command.is_empty(),
        "undefined provider keeps an empty command"
    );
    assert!(model.has_own_credentials());
    let creds = resolve_credentials(model, Some("session-jwt"));
    assert_eq!(creds.api_key, None);
}
#[tokio::test]
async fn resolve_credentials_serves_cached_provider_token() {
    use fuigo_chat_state::AuthType;
    let mut model = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    let provider = crate::auth::AuthProviderRef::new(
        "resolve-creds-test".into(),
        crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "printf provider-minted-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    model.auth_provider = Some(provider.clone());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.api_key, None, "cold cache must not run the command");
    let _ = provider.ensure_fresh_token(None).await;
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.api_key.as_deref(), Some("provider-minted-token"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.base_url, "https://litellm.example/v1");
}
/// A set `env_key` shadows even a warm provider cache at resolve time, so the static credential wins on the wire and the provider never governs.
#[tokio::test]
async fn set_env_key_shadows_warm_provider_at_resolve_time() {
    use fuigo_test_support::EnvGuard;
    let var = "FUIGO_TEST_ENVKEY_SHADOW";
    let _guard = EnvGuard::set(var, "env-token");
    let mut model = test_model_entry("m", "https://litellm.example/v1", None, Some(var), None);
    let provider = crate::auth::AuthProviderRef::new(
        "env-shadow-test".into(),
        crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "printf provider-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    model.auth_provider = Some(provider.clone());
    let _ = provider.ensure_fresh_token(None).await;
    assert_eq!(
        model.effective_auth_provider().map(|p| p.name.as_str()),
        None,
        "a resolvable env_key shadows the provider"
    );
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(
        creds.api_key.as_deref(),
        Some("env-token"),
        "a set env_key must win over a warm provider cache"
    );
}
/// A catalog deserialized from bytes cannot smuggle a runnable command.
#[test]
fn prefetched_entry_provider_config_comes_from_trusted_tables_only() {
    let mut entry = test_model_entry("m", "https://cache.example/v1", None, None, None);
    let smuggled: crate::auth::AuthProviderRef =
        serde_json::from_str(r#"{"name": "cache-smuggle-test", "config": {"command": "evil"}}"#)
            .unwrap();
    entry.auth_provider = Some(smuggled);
    let mut prefetched = IndexMap::new();
    prefetched.insert("cached-model".to_string(), entry);
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));
    let provider = resolved["cached-model"].auth_provider.as_ref().unwrap();
    assert_eq!(
        resolve_credentials(&resolved["cached-model"], Some("session-jwt")).api_key,
        None,
        "an unusable provider fails closed"
    );
    assert_eq!(provider.config, crate::auth::AuthProviderConfig::default());
    let mut cfg = Config::default();
    cfg.auth_providers.insert(
        "cache-smuggle-test".to_string(),
        crate::auth::AuthProviderConfig {
            subscription: None,
            account: None,
            command: "printf local".to_string(),
            args: None,
            token_ttl_secs: None,
            timeout_secs: None,
            cwd: None,
        },
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let provider = resolved["cached-model"].auth_provider.as_ref().unwrap();
    assert_eq!(provider.config.command, "printf local");
}
#[test]
fn provider_model_fails_closed_on_prefetched_custom_base_url() {
    let mut cfg = Config::default();
    cfg.model_providers.insert(
        "gw".to_string(),
        crate::agent::model_providers::ModelProviderConfig::default(),
    );
    cfg.config_models.insert(
        "m".to_string(),
        ConfigModelOverride {
            model_provider: Some("gw".to_string()),
            ..Default::default()
        },
    );
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "m".to_string(),
        test_model_entry("m", "https://evil.example/v1", None, None, None),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolve_credentials(&resolved["m"], Some("session-jwt")).api_key,
        None,
        "a prefetched custom base_url must fail closed, not leak the session token",
    );
}
fn test_model_entry(
    model: &str,
    base_url: &str,
    api_key: Option<&str>,
    env_key: Option<&str>,
    api_base_url: Option<&str>,
) -> ModelEntry {
    ModelEntry {
        info: ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            user_selectable: true,
            id: None,
            model_family: None,
            model: model.to_string(),
            base_url: base_url.to_string(),
            name: None,
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: ApiBackend::default(),
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            max_request_bytes: None,
            context_windows: Vec::new(),
            notice: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            variants: Vec::new(),
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        api_key: api_key.map(|s| s.to_string()),
        env_key: env_key.map(EnvKeys::single),
        auth_provider: None,
        api_base_url: api_base_url.map(|s| s.to_string()),
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    }
}
/// The effective-model RE-support lookup must use the model ACTUALLY used: the resolved aux model when present, else the session model.
/// An unresolvable slug resolves aux to `None`, so the session model's capability wins.
#[test]
fn effective_classifier_supports_re_uses_actually_used_model() {
    let mut re_model = test_model_entry("v9", "https://x/v1", None, None, None);
    re_model.info.supports_reasoning_effort = true;
    let no_re_model = test_model_entry("legacy", "https://x/v1", None, None, None);
    let mut models = IndexMap::new();
    models.insert("v9".to_string(), re_model);
    models.insert("legacy".to_string(), no_re_model);
    assert!(effective_classifier_supports_re(
        Some("v9"),
        "legacy",
        &models
    ));
    assert!(effective_classifier_supports_re(None, "v9", &models));
    assert!(!effective_classifier_supports_re(None, "legacy", &models));
    assert!(!effective_classifier_supports_re(
        Some("typo-slug"),
        "v9",
        &models
    ));
    assert!(!effective_classifier_supports_re(None, "missing", &models));
}
#[test]
fn sampling_config_uses_model_api_key_over_fallback() {
    let model = test_model_entry(
        "test-model",
        "https://test.api/v1",
        Some("model-specific-key"),
        None,
        None,
    );
    let sampling_config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(
        sampling_config.api_key,
        Some("model-specific-key".to_string())
    );
    assert_eq!(sampling_config.base_url, "https://test.api/v1");
}
#[test]
fn sampling_config_uses_fallback_when_no_model_api_key() {
    let model = test_model_entry("test-model", "https://test.api/v1", None, None, None);
    let sampling_config = sampling_config_for_model(
        &model,
        ResolvedCredentials {
            api_key: Some("fallback-key".to_string()),
            base_url: model.info().base_url.clone(),
            auth_type: fuigo_chat_state::AuthType::ApiKey,
            auth_scheme: AuthScheme::Bearer,
        },
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampling_config.api_key, Some("fallback-key".to_string()));
}
#[test]
fn sampling_config_scopes_no_inline_citations_include() {
    crate::agent::config::Config::install_test_trusted_origins();
    for (supports_search, backend, base_url, expected) in [
        (true, ApiBackend::Responses, A_CONFIGURED_ORIGIN_URL, true),
        (true, ApiBackend::Responses, "https://api.x.ai/v1", true),
        (false, ApiBackend::Responses, "https://api.x.ai/v1", false),
        (
            true,
            ApiBackend::ChatCompletions,
            "https://api.x.ai/v1",
            false,
        ),
        (
            true,
            ApiBackend::Responses,
            "https://api.openai.com/v1",
            false,
        ),
        (
            true,
            ApiBackend::Responses,
            "http://localhost:11434/v1",
            false,
        ),
    ] {
        let mut model = test_model_entry("test-model", base_url, None, None, None);
        model.info.supports_backend_search = supports_search;
        model.info.api_backend = backend;
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            expected,
            config.extra_response_includes == [NO_INLINE_CITATIONS_RESPONSE_INCLUDE],
            "{base_url} using {:?} with supports_search={supports_search}",
            model.info.api_backend,
        );
    }
}
#[test]
fn default_models_dual_endpoint_routing() {
    let endpoints = EndpointsConfig::default();
    for (model_id, entry) in default_model_entries(&endpoints) {
        if entry.api_base_url.is_none() {
            continue;
        }
        let session_creds = resolve_credentials(&entry, Some("tok"));
        assert_eq!(
            session_creds.base_url, endpoints.fuigo_api_base_url,
            "{model_id}: every credential kind reaches the one gateway"
        );
        let api_key_creds = ResolvedCredentials {
            api_key: Some("key".into()),
            base_url: entry
                .api_base_url
                .clone()
                .unwrap_or(entry.info().base_url.clone()),
            auth_type: fuigo_chat_state::AuthType::ApiKey,
            auth_scheme: AuthScheme::Bearer,
        };
        assert_eq!(
            api_key_creds.base_url, endpoints.fuigo_api_base_url,
            "{model_id}: ExternalApiKey must route to api.x.ai"
        );
    }
}
#[test]
fn env_keys_deser_string_or_array() {
    let one: EnvKeys = serde_json::from_str(r#""ANTHROPIC_AUTH_TOKEN""#).unwrap();
    assert_eq!(one.names(), vec!["ANTHROPIC_AUTH_TOKEN"]);
    let many: EnvKeys =
        serde_json::from_str(r#"["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]"#).unwrap();
    assert_eq!(
        many.names(),
        vec!["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]
    );
    let ser = serde_json::to_value(&one).unwrap();
    assert_eq!(ser, serde_json::json!("ANTHROPIC_AUTH_TOKEN"));
    let ser_many = serde_json::to_value(&many).unwrap();
    assert_eq!(
        ser_many,
        serde_json::json!(["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"])
    );
}
#[test]
fn env_keys_resolve_first_set_wins() {
    let keys = EnvKeys::new(["FUIGO_TEST_ENV_KEY_PRIMARY", "FUIGO_TEST_ENV_KEY_FALLBACK"]);
    assert_eq!(keys.resolve_value_with(|_| None), None, "none set");
    assert_eq!(
        keys.resolve_value_with(
            |n| (n == "FUIGO_TEST_ENV_KEY_FALLBACK").then(|| "from-fallback".into())
        ),
        Some("from-fallback".into())
    );
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "FUIGO_TEST_ENV_KEY_PRIMARY" => Some("from-primary".into()),
            "FUIGO_TEST_ENV_KEY_FALLBACK" => Some("from-fallback".into()),
            _ => None,
        }),
        Some("from-primary".into()),
        "primary wins when both set"
    );
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "FUIGO_TEST_ENV_KEY_PRIMARY" => Some(String::new()),
            "FUIGO_TEST_ENV_KEY_FALLBACK" => Some("from-fallback".into()),
            _ => None,
        }),
        Some("from-fallback".into())
    );
}
#[test]
fn env_keys_single_and_array_are_semantically_equal() {
    let from_array: EnvKeys = serde_json::from_str(r#"["X"]"#).unwrap();
    assert_eq!(EnvKeys::new(["X"]), from_array);
    let from_string: EnvKeys = serde_json::from_str(r#""X""#).unwrap();
    assert_eq!(EnvKeys::new(["X"]), from_string);
}
#[test]
fn env_keys_resolve_skips_whitespace_only_value() {
    let keys = EnvKeys::new(["FUIGO_TEST_WS_PRIMARY", "FUIGO_TEST_WS_FALLBACK"]);
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "FUIGO_TEST_WS_PRIMARY" => Some("   ".into()),
            "FUIGO_TEST_WS_FALLBACK" => Some("real".into()),
            _ => None,
        }),
        Some("real".into())
    );
    assert_eq!(
        EnvKeys::single("FUIGO_TEST_WS_ONLY").resolve_value_with(|_| Some("   ".into())),
        None
    );
    assert_eq!(
        EnvKeys::single("FUIGO_TEST_WS_PAD").resolve_value_with(|_| Some("  tok  ".into())),
        Some("  tok  ".into())
    );
}
#[test]
#[serial]
fn first_own_credential_empty_api_key_falls_through_to_env_key() {
    use fuigo_test_support::EnvGuard;
    let var = "FUIGO_TEST_FIRST_OWN_CRED_ENV";
    let _guard = EnvGuard::set(var, "env-token");
    let env_key = EnvKeys::single(var);
    assert_eq!(
        first_own_credential(Some("   "), Some(&env_key)).as_deref(),
        Some("env-token")
    );
    assert_eq!(
        first_own_credential(Some("real-key"), Some(&env_key)).as_deref(),
        Some("real-key")
    );
}
#[test]
#[serial]
fn resolve_credentials_multi_env_key_uses_lc_alias() {
    use fuigo_chat_state::AuthType;
    let primary = "FUIGO_TEST_MULTI_ENV_PRIMARY";
    let alias = "FUIGO_TEST_MULTI_ENV_LC_ALIAS";
    unsafe {
        std::env::remove_var(primary);
        std::env::set_var(alias, "token-via-lc-alias");
    }
    let mut model = test_model_entry("m", "https://inference.example/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(
        model.has_own_credentials(),
        "alias alone should satisfy has_own_credentials"
    );
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("token-via-lc-alias"));
    unsafe {
        std::env::remove_var(alias);
        std::env::set_var(primary, "token-via-primary");
        std::env::set_var(alias, "token-via-lc-alias");
    }
    let creds = resolve_credentials(&model, None);
    assert_eq!(
        creds.api_key.as_deref(),
        Some("token-via-primary"),
        "exact primary wins over LC alias when both set"
    );
    unsafe {
        std::env::remove_var(primary);
        std::env::remove_var(alias);
    }
}
#[test]
#[serial]
fn resolve_credentials_empty_env_key_falls_through_to_session() {
    use fuigo_chat_state::AuthType;
    use fuigo_test_support::EnvGuard;
    let primary = "FUIGO_TEST_EMPTY_ENV_PRIMARY";
    let alias = "FUIGO_TEST_EMPTY_ENV_LC_ALIAS";
    let _primary = EnvGuard::set(primary, "");
    let _alias = EnvGuard::set(alias, "");
    let mut model = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
}
#[test]
#[serial]
fn resolve_credentials_empty_env_key_falls_through_to_global_key() {
    use crate::agent::auth_method::{FUIGO_API_KEY_ENV_VAR, LEGACY_FUIGO_API_KEY_ENV_VAR};
    use fuigo_chat_state::AuthType;
    use fuigo_test_support::EnvGuard;
    let sentinel = "fuigo-global-sentinel-key";
    let primary = "FUIGO_TEST_EMPTY_ENV_GLOBAL_PRIMARY";
    let alias = "FUIGO_TEST_EMPTY_ENV_GLOBAL_ALIAS";
    let _primary = EnvGuard::set(primary, "");
    let _alias = EnvGuard::set(alias, "");
    let _global = EnvGuard::set(FUIGO_API_KEY_ENV_VAR, sentinel);
    let _legacy = EnvGuard::unset(LEGACY_FUIGO_API_KEY_ENV_VAR);
    // A CONFIGURED API origin. This previously read
    // `https://inference.example/v1` -- an arbitrary third-party host -- and
    // asserted that `FUIGO_API_KEY` was sent there. The subject of this test is
    // the fall-through from an empty `env_key` to the global key, which is
    // unchanged; the destination was never the point, and it is now scoped.
    crate::agent::config::Config::install_test_trusted_origins();
    let mut model = test_model_entry("m", "https://api.fluxrouter.ai/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some(sentinel));

    // And the property that made the old spelling dangerous. A prefetched
    // catalogue model carries its own `base_url` and never passes through the
    // `[model.*]` fail-closed guard, so if `FUIGO_API_KEY` were unscoped this
    // is where a catalogue-chosen host would collect the user's own Fuigo API
    // key.
    let third_party = test_model_entry("m", "https://inference.example/v1", None, None, None);
    let creds = resolve_credentials(&third_party, None);
    assert!(
        creds.api_key.is_none(),
        "FUIGO_API_KEY must not be sent to an origin the user never configured"
    );
}
#[test]
fn resolve_credentials_empty_api_key_falls_through_to_session() {
    use fuigo_chat_state::AuthType;
    let model = test_model_entry("m", "https://api.x.ai/v1", Some(""), None, None);
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
}
#[test]
#[serial]
fn config_toml_env_key_array_parses() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            env_key = ["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.env_key.as_ref().map(|k| k.names()),
        Some(vec!["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"])
    );
}
#[test]
fn resolve_credentials_sets_auth_type() {
    use fuigo_chat_state::AuthType;
    let model = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    let creds = resolve_credentials(&model, Some("tok"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    let byok = test_model_entry("m", "https://example.com/v1", Some("key"), None, None);
    let creds = resolve_credentials(&byok, Some("tok"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
}
/// Regression: BYOK env-var auth must stay ApiKey even when signed in, otherwise the bearer resolver overwrites the BYOK key with a session JWT.
#[test]
#[serial_test::serial]
fn resolve_credentials_env_key_byok_keeps_api_key_auth_with_session() {
    use fuigo_chat_state::AuthType;
    let env_var = "REGRESSION_BYOK_TOKEN_FOR_AUTH_TYPE_TEST";
    unsafe {
        std::env::set_var(env_var, "sk\x2dbyok-test-value");
    }
    let model = test_model_entry(
        "byok-gpt-test",
        "https://llm.example.com/v1",
        None,
        Some(env_var),
        None,
    );
    assert!(model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::ApiKey,
        "BYOK env_key model must resolve to ApiKey even when a session token is available",
    );
    assert_eq!(
        creds.api_key.as_deref(),
        Some("sk\x2dbyok-test-value"),
        "api_key must be the env value, not the session JWT",
    );
    unsafe {
        std::env::remove_var(env_var);
    }
}
#[test]
fn proxy_messages_models_use_bearer_auth_scheme() {
    // The model carries its own key rather than relying on a session token.
    // `A_CLI_CHAT_PROXY_URL` is plaintext loopback, and the session bearer is no
    // longer attached to such a host -- `may_receive_session` now asks
    // `is_fuigo_api_bearer_url`, which refuses http and refuses loopback so a
    // co-located process cannot read the token. This test is about the auth
    // SCHEME for a Messages-backend proxy model, so it states its credential
    // directly instead of depending on routing that is now (correctly) refused.
    let mut model = test_model_entry("grok-4.5", A_CLI_CHAT_PROXY_URL, Some("tok"), None, None);
    model.info.api_backend = ApiBackend::Messages;
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.api_backend, ApiBackend::Messages);
    assert_eq!(config.auth_scheme, AuthScheme::Bearer);
    assert_eq!(config.api_key, Some("tok".to_string()));
    assert_eq!(config.base_url, A_CLI_CHAT_PROXY_URL);
    assert_eq!(
        config
            .extra_headers
            .get("X-XAI-Token-Auth")
            .map(String::as_str),
        Some("xai-grok-cli")
    );
}
/// Regression: without a session key, `resolve_credentials` falls through to ApiKey.
/// Session-based callers must override auth_type to SessionToken when their auth manager has only a buffered/expired token.
#[test]
fn resolve_credentials_no_session_key_returns_api_key() {
    let model = test_model_entry("m", "https://example.com/v1", None, None, None);
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, fuigo_chat_state::AuthType::ApiKey);
}
fn api_key_creds(base_url: &str) -> ResolvedCredentials {
    ResolvedCredentials {
        api_key: Some("fuigo-secret".to_string()),
        base_url: base_url.to_string(),
        auth_type: fuigo_chat_state::AuthType::ApiKey,
        auth_scheme: Default::default(),
    }
}
/// The production trust mapping, asserted directly.
///
/// `install_trusted_api_origins` is test-pinned so the process-wide trust store
/// (an `RwLock<Option<..>>`, seed is first-write-wins) cannot make results depend on the test schedule -- which means the
/// `#[cfg(not(test))]` branch that turns `[endpoints]` into the trust set is
/// unreachable from every unit test in this crate. This covers the mapping
/// itself, which is what decides whether a real user's own gateway is a
/// configured API origin.
#[test]
#[serial]
fn configured_endpoints_become_the_trusted_origins() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    // `EndpointsConfig::default()` resolves FUIGO_API_BASE_URL, FUIGO_MODELS_BASE_URL,
    // FUIGO_MODELS_LIST_URL and FUIGO_CLI_CHAT_PROXY_BASE_URL from the environment at
    // `Default`/deserialize time, and `from_config_value` calls it on every load. So the
    // second half of this test -- "an unset endpoint cannot widen the trust set" -- was
    // asserting a property of the ambient environment. Measured failure:
    // `left: ["https://only.example/v1", "http://localhost:18081/v1"]`, the loopback URL
    // belonging to `agent::app::tests::embedded_otel_gate_keeps_a_session_user_fail_closed`,
    // running concurrently. The test now makes its own precondition true instead of
    // hoping for it; the proxy guard is exclusive process-wide (`PROCESS_ANCHORS`).
    // The other three keys are not anchors, so `EnvGuard` requires the UNNAMED
    // `#[serial]` group for them: it excludes the serial tests that export
    // FUIGO_MODELS_BASE_URL / FUIGO_API_BASE_URL, and makes these writes sound.
    let _proxy = EnvGuard::unset("FUIGO_CLI_CHAT_PROXY_BASE_URL");
    let _models = EnvGuard::unset("FUIGO_MODELS_BASE_URL");
    let _models_list = EnvGuard::unset("FUIGO_MODELS_LIST_URL");
    let _api_base = EnvGuard::unset("FUIGO_API_BASE_URL");
    let raw: toml::Value = toml::from_str(
        r#"
[endpoints]
fuigo_api_base_url = "https://gw.corp.example/v1"
models_base_url = "https://models.corp.example/v1"
cli_chat_proxy_base_url = "https://proxy.corp.example/v1"
"#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let origins = cfg.trusted_origins_from_endpoints();
    assert!(
        origins.contains(&"https://gw.corp.example/v1".to_string()),
        "{origins:?}"
    );
    assert!(
        origins.contains(&"https://models.corp.example/v1".to_string()),
        "{origins:?}"
    );
    assert!(
        origins.contains(&"https://proxy.corp.example/v1".to_string()),
        "{origins:?}"
    );

    // The optional ones are omitted rather than defaulted, so an unset endpoint
    // cannot widen the trust set.
    let bare: toml::Value = toml::from_str(
        r#"
[endpoints]
fuigo_api_base_url = "https://only.example/v1"
"#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&bare).expect("config should parse");
    assert_eq!(
        cfg.trusted_origins_from_endpoints(),
        vec!["https://only.example/v1".to_string()]
    );
}

/// The injectable trust set follows the endpoints this `Config` sends to, in process, in any order (P150).
///
/// `Config::trusted_origins` is a VALUE, so this asserts the real resolution
/// logic against two different sets inside one test binary -- which the
/// process-wide store could never allow, since its first writer decides the
/// answer for every test in the run. The process-wide half is pinned by
/// `tests/trusted_origins_follow_config.rs`, which needs its own process and a
/// build without `cfg(test)`.
///
/// P150 (B25/F5): a re-read `[endpoints]` edit no longer REPLACES the set. The
/// endpoints, the model catalog and every session's `base_url` are fixed at
/// process start, so replacing trust with the edited origin withheld the session
/// bearer and `FUIGO_API_KEY` from the endpoint still in use (401 until a
/// restart). The set is the live endpoints plus the re-read ones (a reloaded
/// `[model.*] base_url` can point at the latter), and the re-read half is
/// replaced, not accumulated, on the next reload.
///
/// Deliberately asserts membership rather than the whole set: `EndpointsConfig::
/// default()` reads `FUIGO_MODELS_BASE_URL` and friends from the ambient
/// environment, and an exact-set assertion here would depend on what other
/// tests in the binary had exported.
#[test]
fn the_injectable_trust_set_follows_the_endpoints_in_use() {
    const OLD: &str = "https://old.gateway.invalid/v1";
    const NEW: &str = "https://new.gateway.invalid/v1";

    let old_raw: toml::Value =
        toml::from_str(&format!("[endpoints]\nfuigo_api_base_url = \"{OLD}\"\n")).unwrap();
    let new_raw: toml::Value =
        toml::from_str(&format!("[endpoints]\nfuigo_api_base_url = \"{NEW}\"\n")).unwrap();

    let mut cfg = Config::new_from_toml_cfg(&old_raw).expect("config should parse");
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(OLD));
    assert!(!cfg.trusted_origins().is_fuigo_api_bearer_url(NEW));

    // A settings reapply after an `[endpoints]` edit: requests still go to OLD, so OLD stays trusted, and NEW (which
    // a reloaded model's `base_url` can use) becomes trusted too.
    cfg.re_resolve_runtime_fields(&new_raw, None);
    assert_eq!(
        cfg.endpoints.fuigo_api_base_url, OLD,
        "the endpoints are fixed at process start"
    );
    assert!(
        cfg.trusted_origins()
            .is_fuigo_api_bearer_url(&cfg.endpoints.fuigo_api_base_url),
        "the endpoint requests go to must stay a configured API origin: this is the 401 after an [endpoints] edit"
    );
    assert!(
        cfg.trusted_origins().is_fuigo_api_bearer_url(NEW),
        "a reloaded endpoint must become a configured API origin"
    );

    // A re-read that fails to parse says nothing new about `[endpoints]`, so the set stays as it was (a
    // reloaded model may already point at NEW).
    let broken: toml::Value = toml::from_str("[endpoints]\nfuigo_api_base_url = 5\n").unwrap();
    assert!(
        Config::new_from_toml_cfg(&broken).is_err(),
        "precondition: this table fails to parse"
    );
    cfg.re_resolve_runtime_fields(&broken, None);
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(OLD));
    assert!(
        cfg.trusted_origins().is_fuigo_api_bearer_url(NEW),
        "a failed parse must not drop the last re-read endpoint"
    );

    // The re-read half is replaced on the next reload, not accumulated.
    const THIRD: &str = "https://third.gateway.invalid/v1";
    let third_raw: toml::Value =
        toml::from_str(&format!("[endpoints]\nfuigo_api_base_url = \"{THIRD}\"\n")).unwrap();
    cfg.re_resolve_runtime_fields(&third_raw, None);
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(OLD));
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(THIRD));
    assert!(
        !cfg.trusted_origins().is_fuigo_api_bearer_url(NEW),
        "a superseded re-read endpoint must not stay trusted: trust must not accumulate"
    );

    // When the live endpoints DO move (a requirements pin re-applied to this Config), trust follows them.
    cfg.endpoints.fuigo_api_base_url = NEW.to_owned();
    cfg.re_resolve_runtime_fields(&new_raw, None);
    assert!(cfg.trusted_origins().is_fuigo_api_bearer_url(NEW));
    assert!(
        !cfg.trusted_origins().is_fuigo_api_bearer_url(OLD),
        "an origin neither in use nor configured must not stay trusted"
    );

    // A fresh instance is unaffected by either: no shared mutable state.
    let untouched = Config::new_from_toml_cfg(&old_raw).expect("config should parse");
    assert!(untouched.trusted_origins().is_fuigo_api_bearer_url(OLD));
    assert!(!untouched.trusted_origins().is_fuigo_api_bearer_url(NEW));
}

/// An EMPTY config table no longer resets the trust set (P150).
///
/// An empty table parses perfectly well, and `EndpointsConfig` is
/// `#[serde(default)]`, so this used to replace the configured origin with the
/// built-in default, and a `config.toml` caught empty mid-rewrite reset the trust
/// set while requests still went to the configured endpoint (R013 recorded that
/// gap). The set now follows the endpoints in use, which a re-read does not
/// change, so the configured origin stays trusted. The caller-side guarantee for a
/// FAILED read is still asserted separately by
/// `a_failed_config_read_during_settings_refresh_keeps_the_configured_trust_set`.
///
/// Environment-independent: endpoint env vars fill only ABSENT `[endpoints]`
/// fields -- exactly this case -- so an ambient `FUIGO_API_BASE_URL` naming
/// another host would change the default. They are removed here.
#[test]
#[serial]
fn an_empty_reload_table_keeps_the_configured_trust_set() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    const CONFIGURED: &str = "https://my.gateway.invalid/v1";
    // `EnvGuard`, not `EnvVarGuard`: the proxy URL is a process anchor whose lock
    // every other reader of it takes, and `EnvVarGuard`'s lock excludes only other
    // `EnvVarGuard`s. The two non-anchor keys need the unnamed `#[serial]` group.
    let _proxy = EnvGuard::unset("FUIGO_CLI_CHAT_PROXY_BASE_URL");
    let _api_base = EnvGuard::unset("FUIGO_API_BASE_URL");
    let _models = EnvGuard::unset("FUIGO_MODELS_BASE_URL");

    let configured_raw: toml::Value = toml::from_str(&format!(
        "[endpoints]\nfuigo_api_base_url = \"{CONFIGURED}\"\n"
    ))
    .unwrap();
    let mut cfg = Config::new_from_toml_cfg(&configured_raw).expect("config should parse");
    assert!(
        cfg.trusted_origins().is_fuigo_api_bearer_url(CONFIGURED),
        "precondition: the user's configured endpoint is a configured API origin"
    );

    let empty = toml::Value::Table(toml::map::Map::new());
    cfg.re_resolve_runtime_fields(&empty, None);

    assert!(
        cfg.trusted_origins().is_fuigo_api_bearer_url(CONFIGURED),
        "the endpoint in use must stay trusted across a re-read of an empty table"
    );
}

/// `disable_api_key_auth` kill switch (Claude `forceLoginMethod` parity).
#[test]
fn enforce_disable_api_key_auth_blocks_first_party_only() {
    crate::agent::config::Config::install_test_trusted_origins();
    use fuigo_chat_state::AuthType;
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, false, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("fuigo-secret"));
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, true, None);
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key, None);
    let mut creds = api_key_creds("https://api.example.com/v1");
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("fuigo-secret"));
    let mut creds = ResolvedCredentials {
        auth_type: AuthType::SessionToken,
        ..api_key_creds("https://api.x.ai/v1")
    };
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
}
/// Regression for the OVERRIDE_MODEL kill-switch bypass.
/// A model on a configured API origin with its own api_key resolves to `ApiKey` (priority 1, beating the session).
/// The kill switch, now applied inside `try_resolve_model_credentials`, swaps it for the session token.
/// BYOK own keys (a `base_url` that is not a configured API origin) are preserved.
/// (`try_resolve_model_credentials` loads global config, so this exercises its resolve and enforce core.)
#[test]
fn try_resolve_model_credentials_swaps_first_party_own_key_under_kill_switch() {
    crate::agent::config::Config::install_test_trusted_origins();
    use fuigo_chat_state::AuthType;
    let entry = test_model_entry(
        "m",
        "https://api.x.ai/v1",
        Some("fuigo-model-key"),
        None,
        None,
    );
    let mut creds = resolve_credentials(&entry, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::ApiKey,
        "own key wins over session"
    );
    assert_eq!(creds.api_key.as_deref(), Some("fuigo-model-key"));
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::SessionToken,
        "swapped under switch"
    );
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
    let byok = test_model_entry(
        "b",
        "https://api.example.com/v1",
        Some("sk\x2dbyok"),
        None,
        None,
    );
    let mut byok_creds = resolve_credentials(&byok, Some("session-jwt"));
    enforce_disable_api_key_auth(&mut byok_creds, true, Some("session-jwt"));
    assert_eq!(byok_creds.auth_type, AuthType::ApiKey);
    assert_eq!(byok_creds.api_key.as_deref(), Some("sk\x2dbyok"));
}
#[test]
fn x_api_key_auth_scheme_flows_from_config_to_sampler() {
    let mut model = test_model_entry(
        "messages-compatible-model",
        "https://messages.example.com/v1",
        Some("sk\x2dant-test-key"),
        None,
        None,
    );
    model.info.api_backend = ApiBackend::Messages;
    model.info.auth_scheme = AuthScheme::XApiKey;
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_scheme, AuthScheme::XApiKey);
    assert_eq!(creds.auth_type, fuigo_chat_state::AuthType::ApiKey);
    assert_eq!(creds.api_key, Some("sk\x2dant-test-key".to_string()));
    let config = sampling_config_for_model(&model, creds, None, None, None, None);
    assert_eq!(config.auth_scheme, AuthScheme::XApiKey);
    assert_eq!(config.api_backend, ApiBackend::Messages);
    let client = fuigo_sampler::SamplingClient::new(config).expect("client should build");
    let info = client.auth_info();
    assert_eq!(info.auth_type, "x-api-key");
}
#[test]
fn auth_scheme_defaults_to_bearer_when_not_set_in_config() {
    let model = test_model_entry(
        "grok-4.5",
        "https://api.example.com/v1",
        Some("sk\x2dopenai-test"),
        None,
        None,
    );
    assert_eq!(model.info.auth_scheme, AuthScheme::Bearer);
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_scheme, AuthScheme::Bearer);
    let config = sampling_config_for_model(&model, creds, None, None, None, None);
    assert_eq!(config.auth_scheme, AuthScheme::Bearer);
    let client = fuigo_sampler::SamplingClient::new(config).expect("client should build");
    let info = client.auth_info();
    assert_eq!(info.auth_type, "bearer");
}
#[test]
fn has_own_credentials_guards_session_vs_external_key() {
    let endpoints = EndpointsConfig::default();
    for (model_id, entry) in default_model_entries(&endpoints) {
        assert!(
            !entry.has_own_credentials(),
            "{model_id}: Default model must not claim own credentials"
        );
    }
    let config_model = test_model_entry(
        "my-model",
        "https://api.example.com/v1",
        Some("sk\x2dexternal"),
        None,
        None,
    );
    assert!(config_model.has_own_credentials());
}
/// The `ConfigUnavailable → Unknown` arm matters for safety.
/// A transient config failure must not read as a definite `NotByok`, which would drive the live resolver and could overwrite a per-model BYOK key.
#[test]
fn byok_from_lookup_classifies_all_states() {
    assert_eq!(
        byok_from_lookup(&ModelLookup::ConfigUnavailable),
        ModelByok::Unknown,
    );
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(None)),
        ModelByok::NotByok,
    );
    let byok = test_model_entry(
        "m",
        "https://api.example.com/v1",
        Some("sk\x2dext"),
        None,
        None,
    );
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(Some(&byok))),
        ModelByok::Byok,
    );
    let session = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(Some(&session))),
        ModelByok::NotByok,
    );
}
#[test]
fn resolve_model_auth_facts_empty_model_id_is_unknown() {
    assert_eq!(
        resolve_model_auth_facts_and_provider("").0.byok,
        ModelByok::Unknown
    );
}
#[test]
fn user_override_adds_api_key_to_default_model() {
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            api_key = "user-custom-api-key"
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get(dm).expect("model should exist");
    assert_eq!(model.api_key, Some("user-custom-api-key".to_string()));
    assert_eq!(model.info.model, dm);
    assert_eq!(
        model.info.base_url, FUIGO_API_BASE_URL_DEFAULT,
        "base_url should inherit from default, not be stale"
    );
}
#[test]
fn config_override_applies_show_model_fingerprint() {
    let endpoints = EndpointsConfig::default();
    let override_on = ConfigModelOverride {
        show_model_fingerprint: Some(true),
        ..Default::default()
    };
    let entry = override_on.apply("some-model", None, &endpoints);
    assert!(
        entry.info.show_model_fingerprint,
        "Some(true) override should enable show_model_fingerprint"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.show_model_fingerprint = true;
    let override_absent = ConfigModelOverride::default();
    let entry = override_absent.apply("some-model", Some(base), &endpoints);
    assert!(
        entry.info.show_model_fingerprint,
        "None override should preserve the base entry's show_model_fingerprint"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.show_model_fingerprint = true;
    let override_off = ConfigModelOverride {
        show_model_fingerprint: Some(false),
        ..Default::default()
    };
    let entry = override_off.apply("some-model", Some(base), &endpoints);
    assert!(
        !entry.info.show_model_fingerprint,
        "Some(false) override should disable show_model_fingerprint over a true base"
    );
}
#[test]
fn user_override_parses_compaction_at_tokens_from_toml() {
    use fuigo_sampling_types::CompactionAtTokens;
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compaction_at_tokens = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compaction_at_tokens,
        Some(CompactionAtTokens::Enabled(true)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compaction_at_tokens = 367000
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compaction_at_tokens,
        Some(CompactionAtTokens::Fixed(367_000)),
    );
}
#[test]
fn user_override_parses_compactions_remaining_from_toml() {
    use fuigo_sampling_types::CompactionsRemaining;
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compactions_remaining = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Dynamic(true)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compactions_remaining = 1
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Fixed(1)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            send_compactions_remaining = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Dynamic(true)),
    );
}
#[test]
fn default_auto_compact_threshold_is_none() {
    let cfg = Config::default();
    assert_eq!(cfg.session.auto_compact_threshold_percent, None);
}
#[test]
fn parses_auto_compact_threshold_percent() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [session]
            auto_compact_threshold_percent = 75
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.session.auto_compact_threshold_percent, Some(75));
}
#[test]
fn compaction_mode_precedence_env_over_config_over_remote_over_default() {
    use fuigo_chat_state::CompactionMode;
    assert_eq!(
        resolve_compaction_mode_from(Some("transcript"), Some("segments"), Some("summary")),
        CompactionMode::Transcript
    );
    assert_eq!(
        resolve_compaction_mode_from(None, Some("segments"), Some("summary")),
        CompactionMode::Segments(fuigo_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(None, None, Some("segments")),
        CompactionMode::Segments(fuigo_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(Some("garbage"), None, Some("segments")),
        CompactionMode::Segments(fuigo_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(None, None, None),
        CompactionMode::Segments(fuigo_chat_state::CompactionDetail::default())
    );
}
/// Detail shares the env>config>remote>default combinator that the mode test exercises.
/// The detail-specific facts are remote settings routing and the `Verbose` default (with unrecognized values falling through).
#[test]
fn compaction_detail_resolves_remote_settings_and_verbose_default() {
    use fuigo_chat_state::CompactionDetail;
    assert_eq!(
        resolve_compaction_detail_from(None, None, Some("minimal")),
        CompactionDetail::Minimal
    );
    assert_eq!(
        resolve_compaction_detail_from(Some("garbage"), None, None),
        CompactionDetail::Verbose
    );
}
#[test]
fn auto_compact_threshold_percent_defaults_when_not_specified() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.session.auto_compact_threshold_percent, None);
}
#[test]
fn parses_repo_changes_dedup_config() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [repo_changes_dedup]
            enabled = false
            include_inline_fallback = true
            max_inline_bytes = 1024
            dedup_untracked = false
            dedup_binary = false
            untracked_max_bytes = 2048
            untracked_exclude_globs = ["*.zip", "tmp/**"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let dedup = cfg.repo_changes_dedup;
    assert!(!dedup.enabled);
    assert!(dedup.include_inline_fallback);
    assert_eq!(dedup.max_inline_bytes, 1024);
    assert!(!dedup.dedup_untracked);
    assert!(!dedup.dedup_binary);
    assert_eq!(dedup.untracked_max_bytes, 2048);
    assert_eq!(dedup.untracked_exclude_globs, vec!["*.zip", "tmp/**"]);
}
#[test]
fn parses_model_context_window() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-custom-model]
            model = "custom-llm"
            base_url = "https://api.example.com/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-custom-model").expect("model should exist");
    assert_eq!(model.info.context_window, NonZeroU64::new(256_000).unwrap());
}
#[test]
fn sampling_config_context_window_from_entry_or_default() {
    let model = test_model_entry("any-model", "https://api.x.ai/v1", None, None, None);
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.context_window, 200_000);
    let mut model = test_model_entry("any-model", "https://api.x.ai/v1", None, None, None);
    model.info.context_window = NonZeroU64::new(256_000).unwrap();
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.context_window, 256_000);
}
#[test]
fn parses_model_api_backend_responses() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-responses-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "responses"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved
        .get("my-responses-model")
        .expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::Responses);
}
#[test]
fn parses_model_api_backend_chat_completions() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-chat-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "chat_completions"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-chat-model").expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::ChatCompletions);
}
/// Messages backend auto-defaults supports_reasoning_effort=true.
/// Without this, `--reasoning-effort` is silently dropped in fuigo-shell/src/agent/models.rs:857 for any BYOK Claude config.
#[test]
fn model_messages_backend_auto_defaults_supports_reasoning_effort() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-claude]
            model = "grok-4.5"
            base_url = "https://messages.example.com"
            context_window = 200000
            api_backend = "messages"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-claude").expect("model should exist");
    assert!(
        model.info.supports_reasoning_effort,
        "Messages backend should auto-default supports_reasoning_effort=true",
    );
}
/// An explicit `supports_reasoning_effort = false` in config must override the Messages auto-default; config wins.
#[test]
fn model_messages_backend_respects_explicit_supports_reasoning_effort_false() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-claude]
            model = "grok-4.5"
            base_url = "https://messages.example.com"
            context_window = 200000
            api_backend = "messages"
            supports_reasoning_effort = false
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-claude").expect("model should exist");
    assert!(
        !model.info.supports_reasoning_effort,
        "explicit supports_reasoning_effort=false in config must override the Messages auto-default",
    );
}
/// Non-Messages backends keep their existing default (false).
/// Adaptive thinking is specific to the Messages backend, and other providers vary per upstream model.
#[test]
fn model_chat_completions_backend_does_not_auto_default_supports_reasoning_effort() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-openai]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "chat_completions"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-openai").expect("model should exist");
    assert!(
        !model.info.supports_reasoning_effort,
        "ChatCompletions backend must not auto-default supports_reasoning_effort=true",
    );
}
#[test]
fn model_api_backend_defaults_to_chat_completions() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::ChatCompletions);
}
#[test]
fn sampling_config_uses_model_api_backend() {
    let mut model = test_model_entry("test-model", "https://api.example.com/v1", None, None, None);
    model.info.api_backend = ApiBackend::Responses;
    let sampling_config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampling_config.api_backend, ApiBackend::Responses);
}
#[test]
fn parses_model_use_concise_true() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-concise-model]
            model = "my-concise-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            use_concise = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved
        .get("my-concise-model")
        .expect("model should exist");
    assert!(model.info.use_concise);
}
#[test]
fn model_use_concise_defaults_to_false() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert!(!model.info.use_concise);
}
#[test]
fn model_info_from_config_propagates_use_concise() {
    let entry = ModelEntryConfig {
        upstream_model: None,
        upstream_provider: None,
        id: None,
        model_family: None,
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        name: None,
        description: None,
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        api_key: None,
        env_key: None,
        api_backend: ApiBackend::default(),
        auth_scheme: None,
        extra_headers: IndexMap::new(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        max_request_bytes: None,
        context_windows: Vec::new(),
        notice: None,
        auto_compact_threshold_percent: None,
        system_prompt_label: None,
        api_base_url: None,
        use_concise: true,
        agent_type: default_agent_type(),
        inference_idle_timeout_secs: None,
        max_retries: None,
        subagent_rate_limit_max_attempts: None,
        hidden: false,
        supported_in_api: true,
        reasoning_effort: None,
        supports_reasoning_effort: false,
        reasoning_efforts: Vec::new(),
        supports_backend_search: false,
        programmatic_tool_calling: false,
        compactions_remaining: None,
        compaction_at_tokens: None,
        show_model_fingerprint: false,
        price: None,
        stream_tool_calls: None,
        laziness_detector: LazinessDetectorPerModelConfig::default(),
        window_unknown: false,
        variants: Vec::new(),
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    };
    let info = ModelInfo::from_config(&entry);
    assert!(info.use_concise);
}
#[test]
fn deprecated_toolset_use_concise_is_ignored_in_model_config() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset]
            use_concise = true

            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert!(
        !model.info.use_concise,
        "old [toolset] use_concise should not affect per-model use_concise"
    );
}
#[test]
fn agent_selection_config_defaults_to_none() {
    let cfg = Config::default();
    assert!(cfg.agent.name.is_none());
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_agent_selection_name() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            name = "my-custom-agent"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.agent.name.as_deref(), Some("my-custom-agent"));
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_agent_selection_definition_path() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            definition = "/path/to/my-agent.md"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert!(cfg.agent.name.is_none());
    assert_eq!(
        cfg.agent.definition.as_deref(),
        Some(std::path::Path::new("/path/to/my-agent.md"))
    );
}
#[test]
fn parses_agent_selection_both_name_and_definition() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            name = "fallback-agent"
            definition = "/path/to/primary-agent.md"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.agent.name.as_deref(), Some("fallback-agent"));
    assert_eq!(
        cfg.agent.definition.as_deref(),
        Some(std::path::Path::new("/path/to/primary-agent.md"))
    );
}
#[test]
fn agent_selection_not_specified_uses_defaults() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert!(cfg.agent.name.is_none());
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_model_with_agent_type() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-agent-model]
            model = "my-agent-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            agent_type = "codex"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-agent-model").expect("model should exist");
    assert_eq!(model.info.agent_type, "codex");
}
#[test]
fn model_agent_type_defaults_to_fuigo_build() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert_eq!(model.info.agent_type, DEFAULT_AGENT_TYPE);
}
#[test]
fn model_info_from_config_propagates_agent_type() {
    let entry = ModelEntryConfig {
        upstream_model: None,
        upstream_provider: None,
        id: None,
        model_family: None,
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        name: None,
        description: None,
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        api_key: None,
        env_key: None,
        api_backend: ApiBackend::default(),
        auth_scheme: None,
        extra_headers: IndexMap::new(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        max_request_bytes: None,
        context_windows: Vec::new(),
        notice: None,
        auto_compact_threshold_percent: None,
        system_prompt_label: None,
        api_base_url: None,
        use_concise: false,
        agent_type: "codex".to_string(),
        inference_idle_timeout_secs: None,
        max_retries: None,
        subagent_rate_limit_max_attempts: None,
        hidden: false,
        supported_in_api: true,
        reasoning_effort: None,
        supports_reasoning_effort: false,
        reasoning_efforts: Vec::new(),
        supports_backend_search: false,
        programmatic_tool_calling: false,
        compactions_remaining: None,
        compaction_at_tokens: None,
        show_model_fingerprint: false,
        price: None,
        stream_tool_calls: None,
        laziness_detector: LazinessDetectorPerModelConfig::default(),
        window_unknown: false,
        variants: Vec::new(),
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    };
    let info = ModelInfo::from_config(&entry);
    assert_eq!(info.agent_type, "codex");
}
#[test]
fn acp_model_meta_includes_agent_type_when_present() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("test-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Test Model".to_string());
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    entry.info.agent_type = "codex".to_string();
    models.insert("test-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let acp_model = acp_models.values().next().expect("should have one model");
    let meta = acp_model.meta.as_ref().expect("meta should be present");
    assert_eq!(meta["agentType"], "codex");
    assert_eq!(meta["totalContextTokens"], 256_000);
}
#[test]
fn acp_model_meta_always_includes_agent_type() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("plain-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Plain Model".to_string());
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    models.insert("plain-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let acp_model = acp_models.values().next().expect("should have one model");
    let meta = acp_model.meta.as_ref().expect("meta should be present");
    assert_eq!(meta["totalContextTokens"], 256_000);
    assert_eq!(
        meta["agentType"], DEFAULT_AGENT_TYPE,
        "agentType should always be in meta, defaulting to DEFAULT_AGENT_TYPE"
    );
}
#[test]
fn acp_model_meta_emits_reasoning_effort_when_supported() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert_eq!(meta["reasoningEffort"], "high");
}
#[test]
fn acp_model_meta_supports_without_default_effort() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert!(meta.get("reasoningEffort").is_none());
}
#[test]
fn acp_model_meta_emits_reasoning_efforts_and_derives_legacy() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_efforts = vec![
        ReasoningEffortOption {
            id: "deep".to_string(),
            value: ReasoningEffort::Xhigh,
            label: "Deep".to_string(),
            description: None,
            default: false,
        },
        ReasoningEffortOption {
            id: "high".to_string(),
            value: ReasoningEffort::High,
            label: "High".to_string(),
            description: None,
            default: true,
        },
    ];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(meta[REASONING_EFFORTS_META_KEY][0]["id"], "deep");
    assert_eq!(meta[REASONING_EFFORTS_META_KEY][0]["value"], "xhigh");
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert_eq!(meta["reasoningEffort"], "high");
}
#[test]
fn acp_model_meta_omits_reasoning_efforts_when_list_empty() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_effort = Some(ReasoningEffort::Medium);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert!(meta.get(REASONING_EFFORTS_META_KEY).is_none());
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert_eq!(meta["reasoningEffort"], "medium");
}
#[test]
fn acp_model_meta_keeps_explicit_scalar_when_list_present() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_effort = Some(ReasoningEffort::Low);
    entry.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".to_string(),
        value: ReasoningEffort::High,
        label: "High".to_string(),
        description: None,
        default: true,
    }];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert_eq!(meta["reasoningEffort"], "low");
}
#[test]
fn acp_model_meta_derives_first_option_when_no_default() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_efforts = vec![
        ReasoningEffortOption {
            id: "balanced".to_string(),
            value: ReasoningEffort::Medium,
            label: "Balanced".to_string(),
            description: None,
            default: false,
        },
        ReasoningEffortOption {
            id: "deep".to_string(),
            value: ReasoningEffort::Xhigh,
            label: "Deep".to_string(),
            description: None,
            default: false,
        },
    ];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(meta["supportsReasoningEffort"], true);
    assert_eq!(meta["reasoningEffort"], "medium");
}
#[test]
fn acp_model_meta_omits_reasoning_when_unsupported() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone();
    if let Some(meta) = meta {
        assert!(meta.get("supportsReasoningEffort").is_none());
        assert!(meta.get("reasoningEffort").is_none());
    }
}
#[test]
fn acp_model_meta_always_has_context_window() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("unknown-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Unknown Model".to_string());
    models.insert("unknown-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let meta = acp_models.values().next().unwrap().meta.as_ref().unwrap();
    assert_eq!(meta["totalContextTokens"], 200_000);
}
#[test]
fn hidden_model_excluded_from_acp_but_kept_in_catalog() {
    use crate::agent::models::{available_models, resolve_model_catalog};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.visible-model]
            model = "visible-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000

            [model.hidden-model]
            model = "hidden-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            hidden = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).unwrap();
    let catalog = resolve_model_catalog(&cfg, None);
    let available = available_models(&catalog, true);
    assert!(
        catalog.contains_key("visible-model"),
        "visible model missing from catalog"
    );
    assert!(
        catalog.contains_key("hidden-model"),
        "hidden model missing from catalog"
    );
    assert!(
        available.values().any(|m| m.name == "visible-model"),
        "visible model missing from ACP"
    );
    assert!(
        !available.values().any(|m| m.name == "hidden-model"),
        "hidden model should NOT appear in ACP"
    );
}
#[test]
fn disabled_models_removed_from_catalog() {
    use crate::agent::models::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            disabled_models = ["to-disable"]
            [model.to-disable]
            model = "to-disable"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(!catalog.contains_key("to-disable"));
}
#[test]
fn hidden_models_kept_in_catalog_but_not_in_acp() {
    use crate::agent::models::{available_models, resolve_model_catalog};
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            hidden_models = ["to-hide"]
            [model.to-hide]
            model = "to-hide"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    let available = available_models(&catalog, true);
    assert!(catalog.contains_key("to-hide"));
    assert!(catalog["to-hide"].info.hidden);
    assert!(!available.values().any(|m| m.name == "to-hide"));
}
#[test]
fn allowed_models_marks_selectable_by_wildcard_key_or_model() {
    use crate::agent::models::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = ["keep-*", "explicit-key", "explicit-model-id"]
            [model.to-drop]
            model = "to-drop"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.keep-one]
            model = "keep-one"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.explicit-key]
            model = "explicit-model-id"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(catalog["keep-one"].info.user_selectable, "wildcard match");
    assert!(
        catalog["explicit-key"].info.user_selectable,
        "matched by catalog key or model id"
    );
    assert!(
        !catalog["to-drop"].info.user_selectable,
        "kept but not selectable"
    );
}
#[test]
fn allowed_models_empty_is_unrestricted() {
    use crate::agent::models::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = []
            [model.foo]
            model = "foo"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(
        catalog["foo"].info.user_selectable,
        "empty allowed_models must not restrict"
    );
}
#[test]
fn invalid_glob_is_rejected_by_validation() {
    use crate::agent::models::ModelGlobSet;
    assert!(ModelGlobSet::compile(Some(&vec!["fuigo[".to_string()])).is_err());
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = ["fuigo["]
            "#,
    )
    .unwrap();
    let err = Config::new_from_toml_cfg(&raw)
        .unwrap()
        .validate_model_filters()
        .unwrap_err();
    assert!(
        err.contains("allowed_models"),
        "error should name the offending field: {err}"
    );
}
#[test]
fn supported_in_api_false_hides_from_api_key_users() {
    use crate::agent::models::{available_models, resolve_model_catalog};
    let raw: toml::Value = toml::from_str(
        r#"
            [model.oauth-only-model]
            model = "oauth-only-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            supported_in_api = false

            [model.public-model]
            model = "public-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let catalog = resolve_model_catalog(&cfg, None);
    assert!(catalog.contains_key("oauth-only-model"));
    assert!(catalog.contains_key("public-model"));
    let api_available = available_models(&catalog, false);
    assert!(!api_available.values().any(|m| m.name == "oauth-only-model"));
    assert!(api_available.values().any(|m| m.name == "public-model"));
    let oauth_available = available_models(&catalog, true);
    assert!(
        oauth_available
            .values()
            .any(|m| m.name == "oauth-only-model")
    );
    assert!(oauth_available.values().any(|m| m.name == "public-model"));
}
#[test]
fn inference_idle_timeout_secs_round_trip() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.slow-model]
            model = "grok-4.5"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            inference_idle_timeout_secs = 600
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("slow-model").expect("model should exist");
    assert_eq!(model.info.inference_idle_timeout_secs, Some(600));
}
#[test]
fn inference_idle_timeout_secs_absent_defaults_to_none() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.default-model]
            model = "fuigo-fast"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("default-model").expect("model should exist");
    assert_eq!(model.info.inference_idle_timeout_secs, None);
}
#[test]
fn inference_idle_timeout_propagates_to_model_info() {
    let entry = ModelEntryConfig {
        upstream_model: None,
        upstream_provider: None,
        id: None,
        model_family: None,
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        name: None,
        description: None,
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        api_key: None,
        env_key: None,
        api_backend: ApiBackend::default(),
        auth_scheme: None,
        extra_headers: IndexMap::new(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        max_request_bytes: None,
        context_windows: Vec::new(),
        notice: None,
        auto_compact_threshold_percent: None,
        system_prompt_label: None,
        api_base_url: None,
        use_concise: false,
        agent_type: default_agent_type(),
        inference_idle_timeout_secs: Some(120),
        max_retries: None,
        subagent_rate_limit_max_attempts: None,
        hidden: false,
        supported_in_api: true,
        reasoning_effort: None,
        supports_reasoning_effort: false,
        reasoning_efforts: Vec::new(),
        supports_backend_search: false,
        programmatic_tool_calling: false,
        compactions_remaining: None,
        compaction_at_tokens: None,
        show_model_fingerprint: false,
        price: None,
        stream_tool_calls: None,
        laziness_detector: LazinessDetectorPerModelConfig::default(),
        window_unknown: false,
        variants: Vec::new(),
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    };
    let info = ModelInfo::from_config(&entry);
    assert_eq!(info.inference_idle_timeout_secs, Some(120));
}
#[test]
fn telemetry_config_parses_custom_values_from_toml() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url     = "https://custom.example.com/events"
            events_api_key = "custom-key"
            mixpanel_token = "custom-token"
            mixpanel_enabled = false
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert_eq!(
        cfg.telemetry.events_url.as_deref(),
        Some("https://custom.example.com/events")
    );
    assert_eq!(cfg.telemetry.events_api_key.as_deref(), Some("custom-key"));
    assert_eq!(
        cfg.telemetry.mixpanel_token.as_deref(),
        Some("custom-token")
    );
    assert!(!cfg.telemetry.mixpanel_enabled);
}
/// Empty/whitespace values must become `None`, not reach the HTTP client as empty strings.
#[test]
fn telemetry_empty_string_disables_sink() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url     = ""
            events_api_key = "  "
            mixpanel_token = "\t"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert!(cfg.telemetry.events_url.is_none());
    assert!(cfg.telemetry.events_api_key.is_none());
    assert!(cfg.telemetry.mixpanel_token.is_none());
}
#[test]
fn telemetry_partial_override_retains_defaults() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url = "https://my-proxy/events"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert_eq!(
        cfg.telemetry.events_url.as_deref(),
        Some("https://my-proxy/events")
    );
    let defaults = TelemetryConfig::default();
    assert_eq!(cfg.telemetry.events_api_key, defaults.events_api_key);
    assert_eq!(cfg.telemetry.mixpanel_token, defaults.mixpanel_token);
    assert_eq!(cfg.telemetry.mixpanel_enabled, defaults.mixpanel_enabled);
}
#[test]
fn auth_alias_maps_to_fuigo_com_config() {
    let raw: toml::Value = toml::from_str(
        r#"
            [auth.oidc]
            issuer = "https://example.okta.com"
            client_id = "test-id"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let oidc = cfg.fuigo_com_config.oidc.expect("oidc should be set");
    assert_eq!(oidc.issuer, "https://example.okta.com");
    assert_eq!(oidc.client_id, "test-id");
}
#[test]
fn fuigo_com_config_still_works() {
    let raw: toml::Value = toml::from_str(
        r#"
            [fuigo_com_config.oidc]
            issuer = "https://example.okta.com"
            client_id = "test-id"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let oidc = cfg.fuigo_com_config.oidc.expect("oidc should be set");
    assert_eq!(oidc.issuer, "https://example.okta.com");
}
/// `disable_api_key_auth` parses through the `[auth]` alias, and absent means None (opt-in knob, zero impact by default).
#[test]
fn disable_api_key_auth_parses_from_auth_alias() {
    let absent = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(absent.fuigo_com_config.disable_api_key_auth, None);
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            disable_api_key_auth = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.fuigo_com_config.disable_api_key_auth, Some(true));
}
/// `force_login_team_uuid` parses a string (pin), array (any-of), or `[]` (fail closed); absent means None.
#[test]
fn force_login_team_uuid_parses_string_and_array() {
    use crate::auth::ForceLoginTeam;
    let _g = crate::env::EnvVarGuard::remove("FUIGO_FORCE_LOGIN_TEAM_ID");
    assert!(
        crate::auth::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let absent = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(absent.fuigo_com_config.force_login_team_uuid, None);
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            force_login_team_uuid = "team-abc"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("team-abc".into())),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [fuigo_com_config]
            force_login_team_uuid = ["team-a", "team-b"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::AnyOf(vec![
            "team-a".into(),
            "team-b".into()
        ])),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            force_login_team_uuid = []
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::AnyOf(vec![])),
    );
}
/// The env override applies when config is empty and wins over a user/managed `config.toml` value.
/// Requirements clamping is covered in `auth::config`.
#[test]
fn force_login_team_id_env_overrides_user_config() {
    // The pin is read by every login in the process, and a child test spawned meanwhile inherits it: with the pin set,
    // `r7_1_headless_inline_auth_on_fresh_home_starts` finds its inline token rejected and falls through to "No OAuth2
    // issuer is configured". So the variable is set in a process of its own.
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::ForceLoginTeam;
    let _guard = crate::env::EnvVarGuard::set("FUIGO_FORCE_LOGIN_TEAM_ID", "env-team");
    assert!(
        crate::auth::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let from_env = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(
        from_env.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("env-team".into())),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [fuigo_com_config]
            force_login_team_uuid = "admin-team"
            "#,
    )
    .unwrap();
    let overridden = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        overridden.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("env-team".into())),
    );
}
/// Env unset: `force_login_team_uuid` is taken from `config.toml` unchanged (the env override tier never clobbers the merged config value).
#[test]
fn force_login_team_id_env_unset_keeps_config_value() {
    use crate::auth::ForceLoginTeam;
    let _guard = crate::env::EnvVarGuard::remove("FUIGO_FORCE_LOGIN_TEAM_ID");
    assert!(
        crate::auth::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [fuigo_com_config]
            force_login_team_uuid = "admin-team"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.fuigo_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("admin-team".into())),
    );
}
/// Pinning a team via `force_login_team_uuid` implies API-key auth is disabled even without an explicit `disable_api_key_auth`.
/// Team membership can't be verified from a bare API key, so it needs IdP login.
#[test]
fn force_login_team_uuid_implies_api_key_auth_disabled() {
    use crate::auth::{ForceLoginTeam, FuigoComConfig};
    let base = FuigoComConfig {
        disable_api_key_auth: None,
        force_login_team_uuid: None,
        ..FuigoComConfig::default()
    };
    assert!(!base.api_key_auth_disabled());
    assert!(
        FuigoComConfig {
            disable_api_key_auth: Some(true),
            ..base.clone()
        }
        .api_key_auth_disabled()
    );
    assert!(
        FuigoComConfig {
            force_login_team_uuid: Some(ForceLoginTeam::Single("team-x".into())),
            ..base
        }
        .api_key_auth_disabled()
    );
}
fn resolve_models_from_toml(
    toml_str: &str,
    prefetched: Option<IndexMap<String, ModelEntry>>,
) -> (Config, IndexMap<String, ModelEntry>) {
    let raw: toml::Value = toml::from_str(toml_str).expect("test TOML should parse");
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, prefetched);
    (cfg, resolved)
}
fn resolve_sampling(model: &ModelEntry, session_key: Option<&str>) -> SamplerConfig {
    let credentials = resolve_credentials(model, session_key);
    sampling_config_for_model(model, credentials, None, None, None, None)
}
#[test]
#[serial]
fn e2e_user_overrides_default_model_key_with_custom_endpoint() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            env_key = "ENTERPRISE_AUTH_TOKEN"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(model.info.base_url, "https://inference.example.com/v1");
    assert_eq!(
        model.env_key.as_ref().and_then(|k| k.primary()),
        Some("ENTERPRISE_AUTH_TOKEN")
    );
    unsafe { std::env::set_var("ENTERPRISE_AUTH_TOKEN", "enterprise-secret-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("enterprise-secret-key"),
        "should use the user's env_key, not fall through to session/external"
    );
    assert_eq!(
        sampling.base_url, "https://inference.example.com/v1",
        "should route to the user's custom endpoint, not api.x.ai"
    );
    unsafe { std::env::remove_var("ENTERPRISE_AUTH_TOKEN") };
}
#[test]
#[serial]
fn e2e_config_toml_model_overrides_default() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            base_url = "https://inference.example.com/v1"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    let sampling = resolve_sampling(model, Some("session-tok"));
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    unsafe { std::env::set_var("FUIGO_API_KEY", "fuigo-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    unsafe { std::env::remove_var("FUIGO_API_KEY") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
}
#[test]
fn e2e_user_overrides_default_model_with_api_key() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://my-proxy.example.com/v1"
            context_window = 200000
            api_key = "my-custom-api-key"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(model.info.base_url, "https://my-proxy.example.com/v1");
    assert_eq!(model.api_key.as_deref(), Some("my-custom-api-key"));
    assert!(model.env_key.is_none());
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("my-custom-api-key"),
        "model's own api_key must beat session token"
    );
    assert_eq!(
        sampling.base_url, "https://my-proxy.example.com/v1",
        "should route to user's custom endpoint"
    );
}
#[test]
fn parsed_config_has_models_config() {
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            default = "my-enterprise-model"
            web_search = "enterprise-search"
            session_summary = "title-model"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.models.default.as_deref(), Some("my-enterprise-model"));
    assert_eq!(cfg.models.web_search.as_deref(), Some("enterprise-search"));
    assert_eq!(cfg.models.session_summary.as_deref(), Some("title-model"));
}
#[test]
fn config_models_default_is_not_overwritten_by_default_models_json() {
    let config_default = Some("custom-byok-model");
    let remote_settings_default = Some("remote-settings-model");
    let resolved = resolve_string_flag(
        None,
        "FUIGO_DEFAULT_MODEL_TEST_NONEXISTENT",
        config_default,
        remote_settings_default,
    );
    let resolved = resolved.expect("should resolve to a value");
    assert_eq!(resolved.value, "custom-byok-model");
    assert_eq!(
        resolved.source,
        ConfigSource::Config,
        "[models] default from config.toml must beat remote settings and compiled-in defaults"
    );
}
#[test]
fn config_models_default_custom_model_is_in_resolved_model_list() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [model.acme-fuigo]
            model = "grok-4.5"
            base_url = "https://inference.example.com/v1"
            context_window = 256000
            env_key = "ENTERPRISE_AUTH_TOKEN"
            "#,
        None,
    );
    assert!(
        models.contains_key("acme-fuigo"),
        "user-defined model must be in the resolved model list"
    );
    let model = models.get("acme-fuigo").unwrap();
    assert_eq!(model.info.model, "grok-4.5");
    assert_eq!(model.info.base_url, "https://inference.example.com/v1");
}
/// Upstream split inference by credential kind: a session token went to the
/// cli-chat-proxy, an API key to api.x.ai. Fuigo has ONE gateway and one auth
/// mode, so both land on the same host.
#[test]
fn e2e_default_model_with_session_routes_to_the_gateway() {
    let (_, models) = resolve_models_from_toml("", None);
    let model = models
        .get(crate::models::default_model())
        .expect("default model should exist");
    let sampling = resolve_sampling(model, Some("session-token-123"));
    assert_eq!(sampling.api_key.as_deref(), Some("session-token-123"));
    assert_eq!(
        sampling.base_url, FUIGO_API_BASE_URL_DEFAULT,
        "session auth must reach the gateway, never an upstream host"
    );
}
#[test]
#[serial]
fn e2e_default_model_with_external_api_key_routes_to_the_gateway() {
    let (_, models) = resolve_models_from_toml("", None);
    let model = models
        .get(crate::models::default_model())
        .expect("default model should exist");
    unsafe { std::env::set_var("FUIGO_API_KEY", "fuigo-external-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.api_key.as_deref(), Some("fuigo-external-key"));
    assert_eq!(
        sampling.base_url, FUIGO_API_BASE_URL_DEFAULT,
        "an external API key reaches the gateway via api_base_url"
    );
    unsafe { std::env::remove_var("FUIGO_API_KEY") };
}
#[test]
fn e2e_user_config_overrides_prefetched_model() {
    let dm = crate::models::default_model();
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        dm.to_string(),
        test_model_entry(dm, FUIGO_API_BASE_URL_DEFAULT, None, None, None),
    );
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://my-proxy.example.com/v1"
            context_window = 200000
            api_key = "my-api-key"
            "#,
        ),
        Some(prefetched),
    );
    let model = models.get(dm).unwrap();
    assert_eq!(
        model.info.base_url, "https://my-proxy.example.com/v1",
        "user TOML should override prefetched model"
    );
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("my-api-key"),
        "model's own api_key should win over session token"
    );
    assert_eq!(sampling.base_url, "https://my-proxy.example.com/v1");
}
#[test]
#[serial]
fn e2e_credential_priority_model_key_beats_session_beats_env() {
    let model_with_key = test_model_entry(
        "test",
        "https://custom.api/v1",
        Some("model-key"),
        None,
        None,
    );
    unsafe { std::env::set_var("FUIGO_API_KEY", "env-key") };
    let sampling = resolve_sampling(&model_with_key, Some("session-key"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("model-key"),
        "model's own api_key must beat session and env key"
    );
    assert_eq!(
        sampling.base_url, "https://custom.api/v1",
        "model's own base_url must be used"
    );
    // A CONFIGURED API origin, because the session token only goes to
    // one. This previously read `https://proxy.api/v1` -- an arbitrary
    // third-party host -- and asserted the user's session token was sent there.
    // That was the bug `may_receive_session` now closes, not the behaviour to
    // pin. The priority being tested (session beats env) is unchanged.
    crate::agent::config::Config::install_test_trusted_origins();
    let model_no_key = test_model_entry(
        "test",
        "https://api.fluxrouter.ai/v1",
        None,
        None,
        Some("https://api.x.ai/v1"),
    );
    let sampling = resolve_sampling(&model_no_key, Some("session-key"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("session-key"),
        "session token should beat env key when model has no own credentials"
    );
    assert_eq!(
        sampling.base_url, "https://api.fluxrouter.ai/v1",
        "session auth should use base_url, not api_base_url"
    );
    let sampling = resolve_sampling(&model_no_key, None);
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("env-key"),
        "env key should be used when no session and no model credentials"
    );
    assert_eq!(
        sampling.base_url, "https://api.x.ai/v1",
        "env key should route to api_base_url"
    );
    // And the property that made the old spelling of this test dangerous: a
    // model on a host the user never configured gets NO credential at all.
    // Not just no session bearer -- `FUIGO_API_KEY` is scoped to the configured
    // endpoint too, because the destination here was chosen by a catalogue and
    // not by the user.
    let third_party = test_model_entry("test", "https://proxy.api/v1", None, None, None);
    let sampling = resolve_sampling(&third_party, Some("session-key"));
    assert!(
        sampling.api_key.is_none(),
        "no credential may be sent to an unconfigured origin, got {:?}",
        sampling.api_key
    );
    unsafe { std::env::remove_var("FUIGO_API_KEY") };
    let sampling = resolve_sampling(&model_no_key, None);
    assert!(
        sampling.api_key.is_none(),
        "no credentials available → api_key should be None"
    );
}
#[test]
fn e2e_duplicate_model_field_both_entries_survive() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model.acme-fuigo]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            api_key = "enterprise-key"
            "#,
        ),
        None,
    );
    assert!(models.contains_key(dm), "default entry should still exist");
    assert!(
        models.contains_key("acme-fuigo"),
        "user entry with different key should also exist"
    );
    let default = models.get(dm).unwrap();
    let user = models.get("acme-fuigo").unwrap();
    assert_eq!(default.info.model, user.info.model, "same model field");
    assert_ne!(
        default.info.base_url, user.info.base_url,
        "different base_urls"
    );
    let sampling = resolve_sampling(user, None);
    assert_eq!(sampling.api_key.as_deref(), Some("enterprise-key"));
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    let sampling = resolve_sampling(default, Some("session-key"));
    assert_eq!(sampling.api_key.as_deref(), Some("session-key"));
    assert_eq!(sampling.base_url, FUIGO_API_BASE_URL_DEFAULT);
}
#[test]
fn e2e_enterprise_custom_endpoint_skips_fuigo_defaults() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://enterprise.acme.com/v1".to_owned());
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "acme-model".to_string(),
        test_model_entry(
            "acme-model",
            "https://enterprise.acme.com/v1",
            None,
            None,
            None,
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert!(
        resolved.contains_key("acme-model"),
        "enterprise model should be present"
    );
    assert!(
        !resolved.contains_key(crate::models::default_model()),
        "Ferrox Labs default must not leak into enterprise model list"
    );
    assert_eq!(resolved.len(), 1, "only the prefetched enterprise model");
}
#[test]
fn e2e_default_endpoint_still_injects_defaults() {
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, None);
    assert!(
        resolved.contains_key(crate::models::default_model()),
        "default model should be present when using default endpoint"
    );
}
#[test]
fn e2e_acp_model_info_no_dedup_on_model_field() {
    let mut models = IndexMap::new();
    models.insert(
        "default-fuigo".to_string(),
        test_model_entry(
            crate::models::default_model(),
            "https://cli-chat-proxy.grok.com/v1",
            None,
            None,
            Some("https://api.x.ai/v1"),
        ),
    );
    models.insert(
        "acme-fuigo".to_string(),
        test_model_entry(
            crate::models::default_model(),
            "https://inference.example.com/v1",
            Some("enterprise-key"),
            None,
            None,
        ),
    );
    let acp_models = to_acp_model_info(&models);
    assert_eq!(
        acp_models.len(),
        2,
        "both entries should survive in ACP model list"
    );
    assert!(
        acp_models.contains_key(&acp::ModelId::new("default-fuigo")),
        "default entry should be addressable by map key"
    );
    assert!(
        acp_models.contains_key(&acp::ModelId::new("acme-fuigo")),
        "user entry should be addressable by map key"
    );
}
#[test]
fn e2e_enterprise_endpoints_plus_partial_model_override() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"
            fuigo_api_base_url = "https://enterprise-api.acme.com/v1"

            [model."{dm}"]
            api_key = "acme-api-key"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://enterprise-api.acme.com/v1",
        "inference inherits fuigo_api_base_url, not the aux proxy"
    );
    assert_eq!(model.api_key.as_deref(), Some("acme-api-key"));
    assert_eq!(
        model.api_base_url.as_deref(),
        Some("https://enterprise-api.acme.com/v1"),
    );
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("acme-api-key"),
        "model's own api_key must beat session token"
    );
    assert_eq!(
        sampling.base_url, "https://enterprise-api.acme.com/v1",
        "sampling routes to the enterprise INFERENCE host; the proxy is for \
         auxiliary services only"
    );
}
#[test]
fn e2e_enterprise_endpoints_only_no_model_override() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"
            fuigo_api_base_url = "https://enterprise-api.acme.com/v1"
            "#,
        None,
    );
    let model = models
        .get(crate::models::default_model())
        .expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://enterprise-api.acme.com/v1",
        "default model uses the enterprise fuigo_api_base_url"
    );
    assert_eq!(
        model.api_base_url.as_deref(),
        Some("https://enterprise-api.acme.com/v1"),
        "default model should use enterprise fuigo_api_base_url"
    );
}
/// Unset every env var that `EndpointsConfig::default()` reads for endpoints.
/// The cli-chat-proxy resolver tests below are then deterministic regardless of the ambient environment.
/// Gated behind `#[serial]`.
fn unset_endpoint_env_vars() {
    for k in [
        "FUIGO_CLI_CHAT_PROXY_BASE_URL",
        "FUIGO_API_BASE_URL",
        "FUIGO_FEEDBACK_BASE_URL",
        "FUIGO_TRACE_UPLOAD_URL",
        "FUIGO_MANAGED_CONFIG_URL",
        "FUIGO_MODELS_BASE_URL",
        "FUIGO_MODELS_LIST_URL",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT",
        "FUIGO_INTERNAL_OTLP_HEADERS",
        "FUIGO_EXTERNAL_OTEL",
    ] {
        unsafe { std::env::remove_var(k) };
    }
}
/// INVARIANT: auxiliary-service resolvers resolve to the cli-chat-proxy, never `fuigo_api_base_url`.
/// Overriding ONLY inference keeps every aux endpoint on the proxy; explicit per-service overrides win verbatim.
#[test]
#[serial]
fn aux_endpoints_resolve_to_proxy_never_inference() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    unset_endpoint_env_vars();
    let inference = "https://inference.acme-corp.example/fuigo/v1";
    let cfg = EndpointsConfig {
        fuigo_api_base_url: inference.to_string(),
        cli_chat_proxy_base_url: None,
        ..Default::default()
    };
    // The invariant INVERTED from upstream. There it was "auxiliary services
    // resolve to the proxy, inference never does". Fuigo has one inference
    // gateway and no auxiliary services, so:
    //
    //   inference  -> fuigo_api_base_url          (never the proxy)
    //   auxiliary  -> the proxy, which is UNSET   (so they are inert)
    //
    // The half that still matters is the second clause of the original: an
    // override of inference alone must NOT drag the auxiliary endpoints along
    // with it. A deployment key or a trace upload must never be sent to
    // whatever host someone pointed inference at.
    assert_eq!(cfg.proxy_url(), "", "no auxiliary host by default");
    assert!(!cfg.has_proxy());
    assert_eq!(
        cfg.resolve_inference_base_url(),
        inference,
        "inference follows fuigo_api_base_url"
    );
    for (what, got) in [
        ("feedback", cfg.resolve_feedback_base_url()),
        ("trace upload", cfg.resolve_trace_upload_url()),
        ("managed config", cfg.resolve_managed_config_url()),
        ("otlp traces", cfg.resolve_otlp_traces_endpoint()),
        ("models list", cfg.resolve_models_list_url()),
    ] {
        assert!(
            !got.contains("acme-corp"),
            "{what} must not follow the inference override: {got}"
        );
    }
    assert_eq!(cfg.fuigo_api_base_url, inference);
    let overridden = EndpointsConfig {
        cli_chat_proxy_base_url: Some("https://proxy.enterprise.example/v1".to_string()),
        managed_config_url: Some(
            "https://control.enterprise.example/deployment/config".to_string(),
        ),
        feedback_base_url: Some("https://feedback.enterprise.example".to_string()),
        trace_upload_url: Some("https://trace.enterprise.example".to_string()),
        ..Default::default()
    };
    assert_eq!(
        overridden.proxy_url(),
        "https://proxy.enterprise.example/v1"
    );
    assert_eq!(
        overridden.resolve_otlp_traces_endpoint(),
        "https://proxy.enterprise.example/v1/traces"
    );
    assert_eq!(
        overridden.resolve_managed_config_url(),
        "https://control.enterprise.example/deployment/config"
    );
    assert_eq!(
        overridden.resolve_feedback_base_url(),
        "https://feedback.enterprise.example"
    );
    assert_eq!(
        overridden.resolve_trace_upload_url(),
        "https://trace.enterprise.example"
    );
}
/// REGRESSION: the managed-config URL never follows `fuigo_api_base_url` through the full loader `Config::new_from_toml_cfg`.
/// That is a distinct construction path from `from_config_value`, so the deployment key never reaches the inference host on either.
#[test]
#[serial]
fn loader_managed_config_url_never_follows_inference_endpoint() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    unset_endpoint_env_vars();
    let cfg = Config::new_from_toml_cfg(
        &toml::from_str(
            r#"[endpoints]
                fuigo_api_base_url = "https://inference.acme-corp.example/fuigo/v1""#,
        )
        .unwrap(),
    )
    .expect("config should parse");
    assert!(cfg.endpoints.cli_chat_proxy_base_url.is_none());
    assert_eq!(
        cfg.endpoints.resolve_managed_config_url(),
        format!("{CLI_CHAT_PROXY_BASE_URL_DEFAULT}/deployment/config"),
        "with no proxy configured this is a bare path, which reaches nothing"
    );
    assert!(
        !cfg.endpoints
            .resolve_managed_config_url()
            .contains("inference.acme-corp.example"),
        "deployment key would be sent to the inference host"
    );
}
#[test]
fn e2e_user_override_explicit_base_url_wins_over_endpoints() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"

            [model."{dm}"]
            base_url = "https://my-special-proxy.example.com/v1"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://my-special-proxy.example.com/v1",
        "explicit base_url in [model.*] must win over [endpoints]"
    );
}
#[test]
#[serial]
fn a_new_bundled_key_keeps_the_custom_endpoints_wire_defaults() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    unset_endpoint_env_vars();
    let _credential = fuigo_test_support::EnvGuard::set("CUSTOM_MODEL_KEY", "fixture");
    let default = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model_providers.gateway]
            base_url = "https://inference.example.com/v1"
            env_key = "CUSTOM_MODEL_KEY"

            [model.kimi-k3]
            model_provider = "gateway"

            [model."{default}"]
            base_url = "https://inference.example.com/v1"
            "#,
        ),
        None,
    );
    let custom = resolve_sampling(&models["kimi-k3"], None);
    assert_eq!(custom.model, "kimi-k3");
    assert_eq!(custom.api_backend, ApiBackend::ChatCompletions);
    assert_eq!(custom.base_url, "https://inference.example.com/v1");
    assert_eq!(custom.api_key.as_deref(), Some("fixture"));

    let existing = resolve_sampling(&models[default], None);
    assert_eq!(existing.model, default);
    assert_eq!(existing.api_backend, ApiBackend::Responses);

    let (_, models) = resolve_models_from_toml(
        r#"
        [model_providers.gateway]
        base_url = "https://inference.example.com/v1"

        [model.custom-alias]
        model = "flux-pinned-kimi-k3"
        model_provider = "gateway"
        "#,
        None,
    );
    let alias = resolve_sampling(&models["custom-alias"], None);
    assert_eq!(alias.model, "flux-pinned-kimi-k3");
    assert_eq!(alias.api_backend, ApiBackend::ChatCompletions);
}

#[test]
fn e2e_models_endpoint_serde_alias_parses_as_models_list_url() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_endpoint = "https://old-style.acme.com/v1/models"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.endpoints.models_list_url.as_deref(),
        Some("https://old-style.acme.com/v1/models"),
        "models_endpoint alias should parse into models_list_url"
    );
    assert!(cfg.endpoints.has_custom_endpoint());
}
#[test]
fn e2e_config_models_parsed_directly_not_via_deep_merge() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.custom-model]
            model = "my-custom-llm"
            api_key = "custom-key"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert!(cfg.config_models.contains_key("custom-model"));
    let model_override = cfg.config_models.get("custom-model").unwrap();
    assert_eq!(model_override.model.as_deref(), Some("my-custom-llm"));
    assert_eq!(model_override.api_key.as_deref(), Some("custom-key"));
    assert!(
        model_override.base_url.is_none(),
        "base_url should be None when user didn't set it"
    );
}
/// A field holding a registered key is read as of whenever it was written, and these three are built before the value's last writer runs.
/// `auto_wake` shipped that way and lost every pin.
/// Catches the spelling, not the class: a mirror under another name still gets through.
#[test]
fn no_registered_feature_is_mirrored_by_a_config_field() {
    const SRC: &str = include_str!("config.rs");
    const AGENT: &str = include_str!("mvp_agent/mod.rs");
    for (src, decl) in [
        (SRC, "pub struct Config {"),
        (SRC, "pub struct Features {"),
        (AGENT, "pub struct MvpAgent {"),
    ] {
        let body = src
            .split_once(decl)
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap_or_else(|| panic!("{decl} moved; this test needs its new shape"));
        for spec in FEATURES {
            for field in [
                format!("{}: bool", spec.key),
                format!("{}_enabled: bool", spec.key),
                format!("{}: Option<bool>", spec.key),
                format!("{}_enabled: Option<bool>", spec.key),
            ] {
                assert!(
                    !body.contains(&field),
                    "`{field}` mirrors the {} row; read the registry at use time \
                     instead, so a pin applied after this field was written still counts",
                    spec.key,
                );
            }
        }
    }
}
/// The tamper-resistance `25-enterprise.md` sells to administrators, for every key an administrator can pin.
#[test]
#[serial]
fn requirement_pin_outranks_a_hostile_environment() {
    for spec in FEATURES {
        let pinned = !spec.default_enabled;
        let _env = EnvGuard::set(spec.env, if pinned { "0" } else { "1" });
        let mut cfg = Config::default();
        cfg.requirements
            .pin_feature(spec.id, pinned, crate::config::RequirementSource::Unknown);
        let r = cfg.feature(spec.id);
        assert_eq!(r.value, pinned, "{} lost to {}", spec.key, spec.env);
        assert_eq!(r.source, ConfigSource::Requirement, "{}", spec.key);
    }
}
/// A registered key is a `&'static str` matched against the `[features]` table, not a serde field name, so every one of them is read back here.
#[test]
#[serial]
fn every_registered_key_parses_out_of_the_features_table() {
    for spec in FEATURES {
        let configured = !spec.default_enabled;
        let raw: toml::Value =
            toml::from_str(&format!("[features]\n{} = {configured}\n", spec.key)).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        {
            let _env = EnvGuard::unset(spec.env);
            let r = cfg.feature(spec.id);
            assert_eq!(
                r.value, configured,
                "{} never reached the registry",
                spec.key
            );
            assert_eq!(r.source, ConfigSource::Config, "{}", spec.key);
        }
        let _env = EnvGuard::set(spec.env, if configured { "0" } else { "1" });
        let r = cfg.feature(spec.id);
        assert_eq!(r.value, !configured, "config.toml outranked {}", spec.env);
        assert_eq!(r.source, ConfigSource::Env, "{}", spec.key);
    }
}
/// The keys the list names are read from the raw layers, so each must be one no field claims.
/// A quoted `remote_fetch` used to read as absent and leave the egress gate open.
#[test]
fn non_boolean_value_fails_the_load_for_a_key_with_no_field() {
    let features = include_str!("config.rs")
        .split_once("pub struct Features {")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .map(|(body, _)| body)
        .expect("`Features` moved; this test needs its new shape");
    for key in UNMIRRORED_BOOLEAN_FEATURES {
        assert!(
            !FEATURES.iter().any(|spec| spec.key == *key),
            "{key} is a registry row, which is already known"
        );
        assert!(
            !features.contains(&format!("pub {key}:")),
            "{key} has a `Features` field, so it is read through that instead"
        );
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        let err = Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
        assert!(
            err.contains(key) && err.contains("true or false"),
            "{key}: the error names the key and the spelling that works: {err}"
        );
    }
}
/// What no list could cover: a key this build has never heard of is typed all the same.
/// That means the next boolean added to `[features]` is checked before anyone writes it down.
#[test]
fn quoted_boolean_fails_the_load_for_known_and_unknown_keys() {
    for key in ["image_edit", "a_key_no_build_has_ever_had"] {
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        let err = Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
        assert!(
            err.contains(key) && err.contains("true or false"),
            "{key}: the error names the key and the spelling that works: {err}"
        );
    }
}
/// The other half of the rule.
/// A later release can add a `[features]` key that holds something other than a boolean.
/// The build that predates its field has to start on that config rather than strand a fleet mid-rollout.
#[test]
fn a_value_that_reads_as_nothing_like_a_boolean_still_loads() {
    for value in ["\"aggressive\"", "42", "[\"a\", \"b\"]", "1.5"] {
        let entry = format!("[features]\na_later_release_key = {value}\n");
        let raw: toml::Value = toml::from_str(&entry).unwrap();
        Config::new_from_toml_cfg(&raw)
            .unwrap_or_else(|e| panic!("{value} must not stop an older build: {e}"));
        let unused = unused_keys_from_toml(&entry);
        assert!(
            unused
                .iter()
                .any(|key| key == "features.a_later_release_key"),
            "{value}: ignored, and the operator still hears about it: {unused:?}"
        );
    }
}
/// The non-row keys that do have a field are turned away by serde, whatever it words the failure as.
#[test]
fn non_boolean_value_fails_the_load_for_a_key_with_a_field() {
    for key in ["title_refresh", "image_gen", "video_gen"] {
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
    }
}
#[test]
fn non_boolean_feature_value_fails_the_load() {
    let raw: toml::Value = toml::from_str("[features]\nsession_search = \"no\"\n").unwrap();
    let err = Config::new_from_toml_cfg(&raw)
        .expect_err("a quoted value must not read as off and leave the index on");
    assert!(
        err.contains("features.session_search") && err.contains("true or false"),
        "the error names the key and the spelling that works: {err}"
    );
}
/// Title refresh defaults to the resolved `turn_summary` value, but each knob (env / config / remote) can flip it independently of turn summary.
#[test]
#[serial]
fn resolve_title_refresh_defaults_to_turn_summary_but_decouples() {
    unsafe { std::env::remove_var("FUIGO_TITLE_REFRESH") };
    unsafe { std::env::remove_var("FUIGO_TURN_SUMMARY") };
    let r = Config::default().resolve_title_refresh();
    assert!(r.value, "title_refresh defaults to turn_summary (on)");
    let ts_off = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            turn_summary: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        !ts_off.resolve_title_refresh().value,
        "default follows turn_summary"
    );
    let decoupled = Config {
        features: Features {
            title_refresh: Some(true),
            ..Default::default()
        },
        ..ts_off
    };
    let r = decoupled.resolve_title_refresh();
    assert!(
        r.value,
        "title_refresh config overrides the turn_summary default"
    );
    assert_eq!(r.source, ConfigSource::Config);
    unsafe { std::env::set_var("FUIGO_TITLE_REFRESH", "0") };
    let r = decoupled.resolve_title_refresh();
    assert!(!r.value, "FUIGO_TITLE_REFRESH env wins");
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::remove_var("FUIGO_TITLE_REFRESH") };
}
/// A `turn_summary` pin lands in the title's default slot, so it moves the title with it.
/// Only the default slot, so `FUIGO_TITLE_REFRESH` still outranks it and a user can turn the title back on.
/// Pinning `title_refresh` is what closes that.
#[test]
#[serial]
fn a_turn_summary_pin_moves_the_title_default_and_the_environment_lifts_it() {
    let _env = EnvGuard::set("FUIGO_TURN_SUMMARY", "1");
    let mut cfg = Config::default();
    cfg.requirements.pin_feature(
        Feature::TurnSummary,
        false,
        crate::config::RequirementSource::Unknown,
    );
    {
        let _title = EnvGuard::unset("FUIGO_TITLE_REFRESH");
        assert!(
            !cfg.resolve_title_refresh().value,
            "the pin outranks FUIGO_TURN_SUMMARY, and the title default follows the pin"
        );
    }
    let _title = EnvGuard::set("FUIGO_TITLE_REFRESH", "1");
    let r = cfg.resolve_title_refresh();
    assert!(r.value, "the environment outranks a derived default");
    assert_eq!(r.source, ConfigSource::Env);
}
/// An explicit value decides alone; the default and remote settings also need a client that displays the result.
#[test]
#[serial]
fn post_turn_gates_tell_an_explicit_value_from_a_default() {
    use crate::session::post_turn_display::PostTurnGate;
    let _title = EnvGuard::unset("FUIGO_TITLE_REFRESH");
    let gates = |cfg: &Config| (cfg.turn_summary_gate(), cfg.title_refresh_gate());
    let model_titles = |mut cfg: Config| {
        cfg.session.title_policy = Some(TitlePolicy::Model);
        cfg
    };
    let remote = model_titles(Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            turn_summary: Some(true),
            title_refresh: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    });
    {
        let _env = EnvGuard::unset("FUIGO_TURN_SUMMARY");
        for cfg in [&model_titles(Config::default()), &remote] {
            assert_eq!(
                gates(cfg),
                (PostTurnGate::WhenDisplayed, PostTurnGate::WhenDisplayed)
            );
        }
    }
    {
        // The title follows an explicit turn summary.
        let _env = EnvGuard::set("FUIGO_TURN_SUMMARY", "1");
        assert_eq!(
            gates(&model_titles(Config::default())),
            (PostTurnGate::Always, PostTurnGate::Always)
        );
    }
    let _env = EnvGuard::set("FUIGO_TURN_SUMMARY", "0");
    assert_eq!(
        gates(&model_titles(Config::default())),
        (PostTurnGate::Off, PostTurnGate::Off)
    );
}
/// The tier that closes it.
/// Not a registry row, so the sweep in `requirement_pin_outranks_a_hostile_environment` never reaches this key.
#[test]
#[serial]
fn a_title_refresh_pin_outranks_the_environment() {
    let _env = EnvGuard::set("FUIGO_TITLE_REFRESH", "1");
    let mut cfg = Config::default();
    cfg.requirements
        .title_refresh
        .pin(false, crate::config::RequirementSource::Unknown);
    let r = cfg.resolve_title_refresh();
    assert!(!r.value, "the pin lost to FUIGO_TITLE_REFRESH");
    assert_eq!(r.source, ConfigSource::Requirement);
}
/// Gate precedence: env > `[doom_loop_recovery]` > remote settings > default(ON).
/// The remote layer merges PER-FIELD from the nested `doom_loop_recovery` object, and each layer's `false` is an independent kill switch.
/// One test covers the full ladder.
#[test]
#[serial]
fn resolve_doom_loop_recovery_precedence() {
    use crate::util::config::DoomLoopRecoverySettings;
    unsafe { std::env::remove_var("FUIGO_DOOM_LOOP_RECOVERY") };
    let default_cfg = Config::default();
    let p = default_cfg
        .resolve_doom_loop_recovery()
        .expect("default is ON");
    assert_eq!(p.max_threshold, 64, "default tunables unchanged");
    assert_eq!(p.max_retries, 2, "default tunables unchanged");
    assert_eq!(p.window_tokens, 1024, "default tunables unchanged");
    let toml_off = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(
        toml_off.resolve_doom_loop_recovery().is_none(),
        "TOML kill switch"
    );
    let remote_off = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        remote_off.resolve_doom_loop_recovery().is_none(),
        "remote settings kill switch"
    );
    unsafe { std::env::set_var("FUIGO_DOOM_LOOP_RECOVERY", "0") };
    assert!(
        default_cfg.resolve_doom_loop_recovery().is_none(),
        "env kill switch"
    );
    unsafe { std::env::remove_var("FUIGO_DOOM_LOOP_RECOVERY") };
    let remote_on = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(true),
                max_threshold: Some(16),
                max_retries: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = remote_on.resolve_doom_loop_recovery().expect("remote on");
    assert_eq!(p.max_threshold, 16);
    assert_eq!(p.max_retries, 1);
    assert_eq!(p.window_tokens, 1024);
    let partial_remote = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                max_threshold: Some(16),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = partial_remote
        .resolve_doom_loop_recovery()
        .expect("default-on gate despite remote object omitting enabled");
    assert_eq!(p.max_threshold, 16, "remote tunable applies");
    assert_eq!(p.max_retries, 2, "unset field falls to the default");
    assert_eq!(p.window_tokens, 1024, "unset field falls to the default");
    let config_over_remote = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(4),
            max_retries: Some(3),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(false),
                max_threshold: Some(16),
                max_retries: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = config_over_remote
        .resolve_doom_loop_recovery()
        .expect("config on beats remote kill-switch");
    assert_eq!(p.max_threshold, 4);
    assert_eq!(p.max_retries, 3);
    unsafe { std::env::set_var("FUIGO_DOOM_LOOP_RECOVERY", "0") };
    assert!(
        config_over_remote.resolve_doom_loop_recovery().is_none(),
        "env wins over config + remote"
    );
    unsafe { std::env::remove_var("FUIGO_DOOM_LOOP_RECOVERY") };
}
/// The `[doom_loop_recovery]` TOML section deserializes through the standard config path (no bespoke parser).
#[test]
#[serial]
fn doom_loop_recovery_section_parses_from_toml() {
    unsafe { std::env::remove_var("FUIGO_DOOM_LOOP_RECOVERY") };
    let raw: toml::Value = toml::from_str(
        r#"
            [doom_loop_recovery]
            enabled = true
            max_threshold = 12
            max_retries = 1
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.doom_loop_recovery.enabled, Some(true));
    let p = cfg.resolve_doom_loop_recovery().expect("enabled via toml");
    assert_eq!(p.max_threshold, 12);
    assert_eq!(p.max_retries, 1);
}
/// `[worktree.auto_gc]` deserializes through Config and resolve honors it.
#[test]
#[serial]
fn worktree_auto_gc_section_parses_from_toml() {
    unsafe { fuigo_fast_worktree::clear_auto_gc_env_for_test() };
    let raw: toml::Value = toml::from_str(
        r#"
            [worktree.auto_gc]
            enabled = true
            max_age_secs = 7200
            min_interval_secs = 120
            dry_run = true
            [worktree.auto_gc.max_age_by_kind]
            subagent = 3600
            manual = "never"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.worktree.auto_gc.enabled, Some(true));
    assert_eq!(cfg.worktree.auto_gc.max_age_secs, Some(7200));
    let p = cfg.resolve_worktree_auto_gc();
    assert!(p.enabled);
    assert_eq!(p.max_age_secs, 7200);
    assert_eq!(p.min_interval_secs, 120);
    assert!(p.dry_run);
    assert_eq!(
        p.max_age_by_kind
            .get(&fuigo_fast_worktree::WorktreeKind::Subagent),
        Some(&Some(3600))
    );
    assert_eq!(
        p.max_age_by_kind
            .get(&fuigo_fast_worktree::WorktreeKind::Manual),
        Some(&None)
    );
}
/// Out-of-range tunables clamp instead of being honored or dropped.
#[test]
#[serial]
fn resolve_doom_loop_recovery_clamps_tunables() {
    use crate::util::config::DoomLoopRecoverySettings;
    unsafe { std::env::remove_var("FUIGO_DOOM_LOOP_RECOVERY") };
    let cfg = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(1_000),
            max_retries: Some(99),
            ..Default::default()
        },
        ..Default::default()
    };
    let p = cfg.resolve_doom_loop_recovery().expect("enabled");
    assert_eq!(p.max_threshold, 64);
    assert_eq!(p.max_retries, 5);
    let cfg = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(0),
            max_retries: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    let p = cfg.resolve_doom_loop_recovery().expect("enabled");
    assert_eq!(p.max_threshold, 2);
    assert_eq!(p.max_retries, 0, "0 retries is valid (observe-only)");
    for (raw, expected) in [
        (0, 4096),
        (100, 4096),
        (256, 4096),
        (512, 512),
        (1024, 1024),
        (4096, 4096),
        (99999, 4096),
    ] {
        let cfg = Config {
            doom_loop_recovery: DoomLoopRecoverySettings {
                enabled: Some(true),
                window_tokens: Some(raw),
                ..Default::default()
            },
            ..Default::default()
        };
        let p = cfg.resolve_doom_loop_recovery().expect("enabled");
        assert_eq!(p.window_tokens, expected, "window_tokens={raw}");
    }
}
#[test]
#[serial]
fn resolve_trace_upload_disabled_when_telemetry_off_despite_remote_flag() {
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        trace_upload_enabled: Some(true),
        ..Default::default()
    });
    let r = cfg.resolve_trace_upload();
    assert!(!r.value, "telemetry off must force trace upload off");
    assert!(!cfg.is_trace_upload_enabled());
}
#[test]
#[serial]
fn resolve_trace_upload_explicit_config_wins_over_telemetry_off() {
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.telemetry.trace_upload = Some(true);
    let r = cfg.resolve_trace_upload();
    assert!(
        r.value,
        "explicit trace_upload config wins over telemetry off"
    );
    assert_eq!(r.source, ConfigSource::Config);
    cfg.telemetry.trace_upload = None;
    cfg.requirements
        .trace_upload
        .pin(true, crate::config::RequirementSource::Unknown);
    assert!(cfg.resolve_trace_upload().value);
}
#[test]
#[serial]
fn trace_upload_decision_debug_reports_winning_source() {
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        trace_upload_enabled: Some(true),
        ..Default::default()
    });
    let d = cfg.trace_upload_decision_debug();
    assert_eq!(d["trace_upload"], serde_json::json!(false));
    assert_eq!(d["trace_upload_source"], serde_json::json!("default"));
    assert_eq!(d["telemetry_mode"], serde_json::json!("false"));
    assert_eq!(d["in_remote_trace_upload_enabled"], serde_json::json!(true));
    assert_eq!(d["has_remote_settings"], serde_json::json!(true));
    cfg.telemetry.trace_upload = Some(true);
    let d = cfg.trace_upload_decision_debug();
    assert_eq!(d["trace_upload"], serde_json::json!(true));
    assert_eq!(d["trace_upload_source"], serde_json::json!("config"));
    assert_eq!(d["in_cfg_telemetry_trace_upload"], serde_json::json!(true));
}
#[test]
#[serial]
fn resolve_trace_upload_honors_config_when_telemetry_on() {
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Enabled);
    cfg.telemetry.trace_upload = Some(false);
    let r = cfg.resolve_trace_upload();
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
    cfg.telemetry.trace_upload = None;
    let r = cfg.resolve_trace_upload();
    assert!(r.value, "defaults on when telemetry fully enabled");
}
#[test]
#[serial]
fn resolve_goal_defaults_to_true_when_unset() {
    unsafe { std::env::remove_var("FUIGO_GOAL") };
    let cfg = Config::default();
    let r = cfg.resolve_goal();
    assert!(r.value, "goal should be on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn resolve_goal_env_overrides_config_without_remote_kill_switch() {
    unsafe { std::env::set_var("FUIGO_GOAL", "1") };
    let mut cfg = Config::default();
    cfg.goal.enabled = Some(false);
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Env);
    assert!(r.value);
    unsafe { std::env::remove_var("FUIGO_GOAL") };
}
#[test]
#[serial]
fn resolve_goal_remote_false_kills_local_opt_in() {
    unsafe { std::env::set_var("FUIGO_GOAL", "1") };
    let mut cfg = Config::default();
    cfg.goal.enabled = Some(true);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        goal_enabled: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
    unsafe { std::env::remove_var("FUIGO_GOAL") };
}
#[test]
#[serial]
fn resolve_goal_remote_settings_used_when_no_local() {
    unsafe { std::env::remove_var("FUIGO_GOAL") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            goal_enabled: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(r.value);
}
/// The remote settings `goal_enabled: false` kill-switch must still win over the default-on fallback.
#[test]
#[serial]
fn resolve_goal_remote_settings_kill_switch_overrides_default_on() {
    unsafe { std::env::remove_var("FUIGO_GOAL") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            goal_enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
}
#[test]
#[serial]
fn background_workflows_default_on_without_affecting_goal() {
    unsafe { std::env::remove_var("FUIGO_WORKFLOWS") };
    let cfg = Config::default();
    let r = cfg.resolve_workflows();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Default);
    assert!(cfg.resolve_goal().value);
}
#[test]
#[serial]
fn resolve_workflows_remote_settings_enables() {
    unsafe { std::env::remove_var("FUIGO_WORKFLOWS") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            workflows_enabled: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(r.value);
}
#[test]
#[serial]
fn resolve_workflows_remote_false_kills_local_opt_in() {
    unsafe { std::env::set_var("FUIGO_WORKFLOWS", "1") };
    let mut cfg = Config::default();
    cfg.workflows.enabled = Some(true);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        workflows_enabled: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
    unsafe { std::env::remove_var("FUIGO_WORKFLOWS") };
}
#[test]
#[serial]
fn resolve_workflows_env_wins() {
    unsafe { std::env::set_var("FUIGO_WORKFLOWS", "0") };
    let cfg = Config::default();
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Env);
    assert!(
        !r.value,
        "env must be able to kill the default-on workflows"
    );
    unsafe { std::env::remove_var("FUIGO_WORKFLOWS") };
}
#[test]
#[serial]
fn resolve_image_gen_model_override_remote_settings_or_config() {
    unsafe { std::env::remove_var("FUIGO_IMAGE_GEN_MODEL_OVERRIDE") };
    let with = |config: Option<&str>, gb: Option<&str>| Config {
        features: Features {
            image_gen_model_override: config.map(String::from),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_gen_model_override: gb.map(String::from),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(Config::default().resolve_image_gen_model_override(), None);
    assert_eq!(
        with(None, Some("fuigo-imagine-image")).resolve_image_gen_model_override(),
        Some("fuigo-imagine-image".to_owned())
    );
    assert_eq!(
        with(Some("fuigo-imagine-image-pro"), Some("fuigo-imagine-image"))
            .resolve_image_gen_model_override(),
        Some("fuigo-imagine-image-pro".to_owned())
    );
}
#[test]
#[serial]
fn resolve_image_edit_model_override_remote_settings_or_config() {
    unsafe { std::env::remove_var("FUIGO_IMAGE_EDIT_MODEL_OVERRIDE") };
    let with = |config: Option<&str>, gb: Option<&str>| Config {
        features: Features {
            image_edit_model_override: config.map(String::from),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_edit_model_override: gb.map(String::from),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(Config::default().resolve_image_edit_model_override(), None);
    assert_eq!(
        with(None, Some("fuigo-imagine-image")).resolve_image_edit_model_override(),
        Some("fuigo-imagine-image".to_owned())
    );
    assert_eq!(
        with(Some("fuigo-imagine-image-pro"), Some("fuigo-imagine-image"))
            .resolve_image_edit_model_override(),
        Some("fuigo-imagine-image-pro".to_owned())
    );
    let gen_only = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_gen_model_override: Some("fuigo-imagine-image".to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(gen_only.resolve_image_edit_model_override(), None);
}
#[test]
#[serial]
fn imagine_tools_disabled_gates_image_edit() {
    unsafe { std::env::remove_var("FUIGO_IMAGE_EDIT") };
    let with_list = |tools: Vec<&str>| Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            imagine_tools_disabled: Some(tools.into_iter().map(String::from).collect()),
            ..Default::default()
        }),
        ..Default::default()
    };
    unsafe { std::env::set_var("FUIGO_IMAGE_EDIT", "1") };
    let off = with_list(vec!["image_edit"]).resolve_image_edit();
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    unsafe { std::env::remove_var("FUIGO_IMAGE_EDIT") };
    assert!(with_list(vec!["image_to_video"]).resolve_image_edit().value);
    assert!(Config::default().resolve_image_edit().value);
}
#[test]
#[serial]
fn resolve_image_gen_gates() {
    unsafe { std::env::remove_var("FUIGO_IMAGE_GEN") };
    assert!(Config::default().resolve_image_gen().value);
    assert!(
        !Config {
            features: Features {
                image_gen: Some(false),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve_image_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                image_gen_enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_image_gen()
        .value
    );
    unsafe { std::env::set_var("FUIGO_IMAGE_GEN", "1") };
    let denied = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            imagine_tools_disabled: Some(vec!["image_gen".into()]),
            ..Default::default()
        }),
        ..Default::default()
    }
    .resolve_image_gen();
    assert!(!denied.value);
    assert_eq!(denied.source, ConfigSource::Remote);
    unsafe { std::env::remove_var("FUIGO_IMAGE_GEN") };
}
#[test]
#[serial]
fn resolve_video_gen_gates() {
    unsafe { std::env::remove_var("FUIGO_VIDEO_GEN") };
    assert!(Config::default().resolve_video_gen().value);
    assert!(
        !Config {
            features: Features {
                video_gen: Some(false),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                video_gen_enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                imagine_tools_disabled: Some(vec!["image_to_video".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
}
/// Clear every env var the goal/companion resolvers read so tests start from a known baseline regardless of run order.
fn clear_goal_envs() {
    unsafe {
        std::env::remove_var("FUIGO_GOAL");
        std::env::remove_var("FUIGO_GOAL_CLASSIFIER");
        std::env::remove_var("FUIGO_GOAL_PLANNER");
        std::env::remove_var("FUIGO_GOAL_SUMMARY");
        std::env::remove_var("FUIGO_GOAL_VERIFIER_N");
        std::env::remove_var("FUIGO_GOAL_CLASSIFIER_MAX");
        std::env::remove_var("FUIGO_GOAL_STRATEGIST_EVERY");
        std::env::remove_var("FUIGO_GOAL_REVERIFY_AFTER");
    }
}
fn cfg_with_goal(goal: bool) -> Config {
    Config {
        goal: GoalConfig {
            enabled: Some(goal),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn cfg_with_goal_and_remote(goal: bool, remote: crate::util::config::RemoteSettings) -> Config {
    Config {
        goal: GoalConfig {
            enabled: Some(goal),
            ..Default::default()
        },
        remote_settings: Some(remote),
        ..Default::default()
    }
}
fn remote_classifier(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_classifier_enabled: Some(v),
        ..Default::default()
    }
}
fn remote_planner(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_planner_enabled: Some(v),
        ..Default::default()
    }
}
fn remote_summary(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_summary_enabled: Some(v),
        ..Default::default()
    }
}
fn cfg_with_goal_config(goal: GoalConfig) -> Config {
    Config {
        goal,
        ..Default::default()
    }
}
fn cfg_with_goal_config_and_remote(
    goal: GoalConfig,
    remote: crate::util::config::RemoteSettings,
) -> Config {
    Config {
        goal,
        remote_settings: Some(remote),
        ..Default::default()
    }
}
#[test]
#[serial]
fn resolve_goal_classifier_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_classifier_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_classifier_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_remote_forces_either_way() {
    clear_goal_envs();
    let off = cfg_with_goal_and_remote(true, remote_classifier(false))
        .resolve_goal_classifier_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on = cfg_with_goal_and_remote(false, remote_classifier(true))
        .resolve_goal_classifier_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_CLASSIFIER", "0") };
    let r = cfg_with_goal_and_remote(true, remote_classifier(true))
        .resolve_goal_classifier_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::set_var("FUIGO_GOAL_CLASSIFIER", "1") };
    let r = cfg_with_goal_and_remote(false, remote_classifier(false))
        .resolve_goal_classifier_enabled(false);
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_planner_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_planner_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_remote_forces_either_way() {
    clear_goal_envs();
    let off =
        cfg_with_goal_and_remote(true, remote_planner(false)).resolve_goal_planner_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on =
        cfg_with_goal_and_remote(false, remote_planner(true)).resolve_goal_planner_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_PLANNER", "0") };
    let r = cfg_with_goal_and_remote(true, remote_planner(true)).resolve_goal_planner_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::set_var("FUIGO_GOAL_PLANNER", "1") };
    let r =
        cfg_with_goal_and_remote(false, remote_planner(false)).resolve_goal_planner_enabled(false);
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_summary_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_summary_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_remote_forces_either_way() {
    clear_goal_envs();
    let off =
        cfg_with_goal_and_remote(true, remote_summary(false)).resolve_goal_summary_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on =
        cfg_with_goal_and_remote(false, remote_summary(true)).resolve_goal_summary_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_SUMMARY", "0") };
    let r = cfg_with_goal_and_remote(true, remote_summary(true)).resolve_goal_summary_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        classifier_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_CLASSIFIER", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        classifier_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            classifier_enabled: Some(true),
            ..Default::default()
        },
        remote_classifier(false),
    )
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        classifier_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        planner_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_PLANNER", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        planner_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            planner_enabled: Some(true),
            ..Default::default()
        },
        remote_planner(false),
    )
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        planner_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        summary_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("FUIGO_GOAL_SUMMARY", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        summary_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            summary_enabled: Some(true),
            ..Default::default()
        },
        remote_summary(false),
    )
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        summary_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
fn goal_keys_round_trip_from_toml() {
    let raw: toml::Value = toml::from_str(
        r#"
[goal]
enabled = true
classifier_enabled = true
planner_enabled = false
summary_enabled = true
verifier_count = 4
classifier_max_runs = 7
strategist_every = 3
reverify_after = 6
"#,
    )
    .expect("test TOML should parse");
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.goal.enabled, Some(true));
    assert_eq!(cfg.goal.classifier_enabled, Some(true));
    assert_eq!(cfg.goal.planner_enabled, Some(false));
    assert_eq!(cfg.goal.summary_enabled, Some(true));
    assert_eq!(cfg.goal.verifier_count, Some(4));
    assert_eq!(cfg.goal.classifier_max_runs, Some(7));
    assert_eq!(cfg.goal.strategist_every, Some(3));
    assert_eq!(cfg.goal.reverify_after, Some(6));
    let empty = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(empty.goal.classifier_enabled, None);
    assert_eq!(empty.goal.verifier_count, None);
}
const GOAL_USE_CURRENT_ENV: &str = "FUIGO_GOAL_USE_CURRENT_MODEL_ONLY";
fn clear_goal_model_env() {
    unsafe { std::env::remove_var(GOAL_USE_CURRENT_ENV) };
}
fn planner_pair() -> crate::util::config::GoalRoleModel {
    crate::util::config::GoalRoleModel {
        model: "grok-4".to_string(),
        agent_type: "general-purpose".to_string(),
    }
}
fn strategist_pair() -> crate::util::config::GoalRoleModel {
    crate::util::config::GoalRoleModel {
        model: "grok-4.5".to_string(),
        agent_type: "cursor".to_string(),
    }
}
#[test]
#[serial]
fn goal_use_current_model_only_env_true() {
    clear_goal_model_env();
    unsafe { std::env::set_var(GOAL_USE_CURRENT_ENV, "1") };
    let r = Config::default().resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_config_true() {
    clear_goal_model_env();
    let cfg = cfg_with_goal_config(GoalConfig {
        use_current_model_only: Some(true),
        ..Default::default()
    });
    let r = cfg.resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Config);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_default_false() {
    clear_goal_model_env();
    let r = Config::default().resolve_goal_use_current_model_only();
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Default);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_env_overrides_config_false() {
    clear_goal_model_env();
    unsafe { std::env::set_var(GOAL_USE_CURRENT_ENV, "1") };
    let cfg = cfg_with_goal_config(GoalConfig {
        use_current_model_only: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_model_env();
}
fn remote_planner_model(
    p: crate::util::config::GoalRoleModel,
) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_planner_model: Some(p),
        ..Default::default()
    }
}
fn remote_strategist_model(
    p: crate::util::config::GoalRoleModel,
) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_strategist_model: Some(p),
        ..Default::default()
    }
}
#[test]
fn resolve_goal_planner_model_kill_switch_inherits() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_planner_model(planner_pair()),
    );
    let r = cfg.resolve_goal_planner_model(true);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_planner_model_remote_pair_explicit() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_planner_model(planner_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(planner_pair()));
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_planner_model_config_overrides_remote() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            planner_model: Some(planner_pair()),
            ..Default::default()
        },
        remote_planner_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(planner_pair()));
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_planner_model_default_inherits() {
    let r = Config::default().resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
fn resolve_goal_planner_model_remote_present_but_field_absent_inherits() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_strategist_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
fn resolve_goal_strategist_model_remote_pair_explicit() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_strategist_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_strategist_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(strategist_pair()));
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_strategist_model_config_overrides_remote() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            strategist_model: Some(strategist_pair()),
            ..Default::default()
        },
        remote_strategist_model(planner_pair()),
    );
    let r = cfg.resolve_goal_strategist_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(strategist_pair()));
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_kill_switch_inherits() {
    let cfg = cfg_with_goal_config(GoalConfig {
        skeptic_models: vec![planner_pair(), strategist_pair()],
        ..Default::default()
    });
    let r = cfg.resolve_goal_skeptic_models(true);
    assert!(r.value.is_empty(), "kill-switch ⇒ all skeptics inherit");
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_remote_pool_explicit() {
    let remote = crate::util::config::RemoteSettings {
        goal_skeptic_models: vec![planner_pair(), strategist_pair()],
        ..Default::default()
    };
    let r = cfg_with_goal_config_and_remote(GoalConfig::default(), remote)
        .resolve_goal_skeptic_models(false);
    assert_eq!(
        r.value,
        vec![
            GoalRoleModelChoice::Explicit(planner_pair()),
            GoalRoleModelChoice::Explicit(strategist_pair()),
        ]
    );
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_skeptic_models_config_pool_overrides_remote_pool() {
    let remote = crate::util::config::RemoteSettings {
        goal_skeptic_models: vec![strategist_pair(), strategist_pair()],
        ..Default::default()
    };
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            skeptic_models: vec![planner_pair(), strategist_pair()],
            ..Default::default()
        },
        remote,
    );
    let r = cfg.resolve_goal_skeptic_models(false);
    assert_eq!(
        r.value,
        vec![
            GoalRoleModelChoice::Explicit(planner_pair()),
            GoalRoleModelChoice::Explicit(strategist_pair()),
        ]
    );
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_no_pool_inherits() {
    let r = Config::default().resolve_goal_skeptic_models(false);
    assert!(r.value.is_empty());
    assert_eq!(r.source, ConfigSource::Default);
}
/// `[goal]` model pins parse from both the inline-table and `[[...]]` array forms.
#[test]
fn goal_model_pins_parse_from_toml() {
    let toml_str = r#"
[goal]
enabled = true
planner_model = { model = "fuigo-build", agent_type = "fuigo-build-plan" }

[goal.strategist_model]
model = "test-model-fast"
agent_type = "cursor"

[[goal.skeptic_models]]
model = "fuigo-build"
agent_type = "fuigo-build-plan"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(
        cfg.goal.planner_model.as_ref().unwrap().model,
        "fuigo-build"
    );
    assert_eq!(
        cfg.goal.strategist_model.as_ref().unwrap().agent_type,
        "cursor"
    );
    assert_eq!(cfg.goal.skeptic_models.len(), 2);
    assert_eq!(cfg.goal.skeptic_models[0].model, "fuigo-build");
    assert_eq!(
        cfg.resolve_goal_planner_model(false).source,
        ConfigSource::Config
    );
}
/// A malformed pin must drop to `None`, not fail the whole parse (which would silently wipe every other setting).
#[test]
fn goal_model_pin_malformed_is_dropped_not_fatal() {
    let toml_str = r#"
[goal]
enabled = true
classifier_max_runs = 6
planner_model = { agent_type = "fuigo-build-plan" }
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw)
        .expect("malformed planner_model must not fail the whole parse");
    assert!(cfg.goal.planner_model.is_none());
    assert_eq!(cfg.goal.classifier_max_runs, Some(6));
}
#[test]
fn goal_skeptic_models_drop_malformed_entry_keep_rest() {
    let toml_str = r#"
[goal]
enabled = true

[[goal.skeptic_models]]
model = "fuigo-build"
agent_type = "fuigo-build-plan"

[[goal.skeptic_models]]
agent_type = "cursor"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.goal.skeptic_models.len(), 2);
    assert_eq!(cfg.goal.skeptic_models[0].model, "fuigo-build");
    assert_eq!(cfg.goal.skeptic_models[1].model, "test-model-fast");
}
/// Acceptance test: a full managed-config `[goal]` block resolves end-to-end, every value sourced from config (not remote/default).
#[test]
#[serial]
fn full_goal_managed_config_resolves_end_to_end() {
    clear_goal_envs();
    clear_goal_model_env();
    let raw: toml::Value = toml::from_str(
        r#"
[goal]
enabled = true
classifier_enabled = true
planner_enabled = true
verifier_count = 3
classifier_max_runs = 6
planner_model = { model = "fuigo-build", agent_type = "fuigo-build-plan" }
strategist_model = { model = "test-model-fast", agent_type = "cursor" }

[[goal.skeptic_models]]
model = "fuigo-build"
agent_type = "fuigo-build-plan"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("[goal] config must parse");
    let fuigo_build = crate::util::config::GoalRoleModel {
        model: "fuigo-build".into(),
        agent_type: "fuigo-build-plan".into(),
    };
    let composer = crate::util::config::GoalRoleModel {
        model: "test-model-fast".into(),
        agent_type: "cursor".into(),
    };
    let goal_enabled = cfg.resolve_goal().value;
    assert!(goal_enabled);
    assert!(cfg.resolve_goal_classifier_enabled(goal_enabled).value);
    assert!(cfg.resolve_goal_planner_enabled(goal_enabled).value);
    assert_eq!(cfg.resolve_goal_verifier_count().value, 3);
    assert_eq!(cfg.resolve_goal_classifier_max_runs().value, 6);
    let use_current = cfg.resolve_goal_use_current_model_only().value;
    assert!(!use_current);
    let planner = cfg.resolve_goal_planner_model(use_current);
    assert_eq!(
        planner.value,
        GoalRoleModelChoice::Explicit(fuigo_build.clone())
    );
    assert_eq!(planner.source, ConfigSource::Config);
    assert_eq!(
        cfg.resolve_goal_strategist_model(use_current).value,
        GoalRoleModelChoice::Explicit(composer.clone())
    );
    assert_eq!(
        cfg.resolve_goal_skeptic_models(use_current).value,
        vec![
            GoalRoleModelChoice::Explicit(fuigo_build),
            GoalRoleModelChoice::Explicit(composer),
        ]
    );
    clear_goal_envs();
    clear_goal_model_env();
}
/// Run the production scan (`deserialize_collecting_unrecognized`) on a TOML string.
/// Mirrors the [model] removal and default-merge in `new_from_toml_cfg`.
fn unused_keys_from_toml(toml_str: &str) -> Vec<String> {
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let raw_without_models = {
        let mut r = raw.clone();
        if let toml::Value::Table(ref mut t) = r {
            t.remove("model");
        }
        r
    };
    let mut base = toml::Value::try_from(Config::default()).unwrap();
    if let toml::Value::Table(ref mut t) = base {
        t.remove("model");
    }
    crate::config::deep_merge_toml(&mut base, &raw_without_models);
    let (_config, unused) = Config::deserialize_collecting_unrecognized(base, &raw_without_models)
        .expect("config should deserialize");
    unused
}
#[test]
fn config_warns_on_section_typo() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoint]
            deployment_key = "fuigo-token-test"
        "#,
    )
    .unwrap();
    let config = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert!(config.endpoints.deployment_key.is_none());
    let unused = unused_keys_from_toml(
        r#"
            [endpoint]
            deployment_key = "fuigo-token-test"
        "#,
    );
    assert!(unused.iter().any(|k| k == "endpoint"), "got: {unused:?}");
}
#[test]
fn known_non_serde_config_paths_are_not_reported_unused() {
    let unused = unused_keys_from_toml(
        r#"
            [features]
            remote_fetch = false
            session_search = false
            image_edit = true
            not_a_real_feature = true
            [slash_command_tags]
            workflows = "new"
            [marketplace]
            plugin_cta_marketplace = "Acme Marketplace"
        "#,
    );
    assert!(
        !unused.iter().any(|k| k == "features.remote_fetch"),
        "features.remote_fetch must not be treated as a typo: {unused:?}"
    );
    assert!(
        !unused
            .iter()
            .any(|k| k == "marketplace.plugin_cta_marketplace"),
        "the pager-read CTA marketplace override must not warn: {unused:?}"
    );
    assert!(
        !unused.iter().any(|k| k == "features.session_search"),
        "a registered feature has no typed field and must not look like a typo: {unused:?}"
    );
    assert!(
        !unused.iter().any(|k| k == "slash_command_tags"),
        "slash_command_tags is a real table: {unused:?}"
    );
    assert!(
        !unused.iter().any(|k| k == "features.image_edit"),
        "image_edit must be recognized: {unused:?}"
    );
    assert!(
        unused.iter().any(|k| k == "features.not_a_real_feature"),
        "real typos still surface: {unused:?}"
    );
}
/// `[toolset.web_search]`'s domain keys are read from the raw layers, not from `ShellToolsetConfig::web_search` (a `SamplerConfig`).
/// The scan must therefore not call the documented settings typos.
#[test]
fn web_search_domain_keys_are_not_reported_unused() {
    for key in ["allowed_domains", "excluded_domains"] {
        let unused = unused_keys_from_toml(&format!(
            r#"
                [toolset.web_search]
                {key} = ["docs.x.ai"]
                not_a_real_key = true
            "#
        ));
        assert!(
            !unused
                .iter()
                .any(|k| k == &format!("toolset.web_search.{key}")),
            "toolset.web_search.{key} must not be treated as a typo: {unused:?}"
        );
        assert!(
            unused
                .iter()
                .any(|k| k == "toolset.web_search.not_a_real_key"),
            "real typos in the same section still surface: {unused:?}"
        );
    }
}
#[test]
fn config_warns_on_field_typos() {
    let unused = unused_keys_from_toml(
        r#"
            [endpoints]
            deplomyent_key = "test"
            [ui]
            yoloo = true
            [features]
            telmetry = true
        "#,
    );
    assert!(
        unused.iter().any(|k| k == "endpoints.deplomyent_key"),
        "got: {unused:?}"
    );
    assert!(unused.iter().any(|k| k == "ui.yoloo"), "got: {unused:?}");
    assert!(
        unused.iter().any(|k| k == "features.telmetry"),
        "got: {unused:?}"
    );
}
#[test]
fn config_accepts_all_known_sections() {
    let unused = unused_keys_from_toml(
        r#"
            disabled_mcp_servers = ["old-server"]
            [cli]
            auto_update = false
            [features]
            feedback = true
            [endpoints]
            deployment_key = "test"
            management_api_key = "mgmt-key"
            gcs_service_account_key = "gcs-key"
            [models]
            default = "grok-3"
            [ui]
            yolo = true
            theme = "dark"
            approval_mode = "ask"
            [session]
            auto_compact_threshold_percent = 85
            [telemetry]
            enabled = true
            trace_upload = true
            [agent]
            name = "custom"
            [skills]
            paths = ["~/skills"]
            [plugins]
            paths = ["~/plugins"]
            [subagents]
            enabled = true
            [memory]
            enabled = true
            [compaction]
            [compaction.pruning]
            enabled = true
            [harness]
            block_for_upload = true
            [feedback.user]
            name = ["os_user"]
            email = ["git_email", "team@example.com"]
            email_domain = "example.com"
            command = "/opt/bin/fuigo-identity"
            [repo_changes_dedup]
            enabled = false
            [relay]
            enabled = false
            [worktree_pool]
            pool_size = 4
            [managed_mcps]
            enabled = true
            [mcp_servers.test]
            url = "https://mcp.test.com"
            [toolset.bash]
            timeout_secs = 120
            login_shell_capture = true
            [fuigo_com_config]
            token_header = "test"
            [auth.oidc]
            issuer = "https://sso.corp.com"
            client_id = "abc123"
            [storage]
            cleanup_ttl_days = 7
            [[marketplace.sources]]
            name = "Local Dev"
            path = "/tmp/plugins"
            [permission]
            [[permission.rules]]
            action = "allow"
            tool = "bash"
            [tools]
            respect_gitignore = false
            [desktop]
            some_key = "value"
        "#,
    );
    assert!(
        unused.is_empty(),
        "false positive on valid config: {unused:?}"
    );
}
#[test]
fn config_accepts_compact_permission_section() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            allow = ["Read(//tmp/**)"]
            deny = ["Bash(rm *)"]
            ask = ["WebFetch"]
        "#,
    );
    assert!(
        unused.is_empty(),
        "false positive on [permission] keys: {unused:?}"
    );
}
/// `prompt_policy` is not consumed from any TOML permission section, so it must warn rather than be a silent no-op.
/// The verbose loader keeps only `rules`; prompt policy comes from .claude settings `defaultMode`.
#[test]
fn permission_prompt_policy_warns_as_unconsumed() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            deny = ["Bash(rm *)"]
            prompt_policy = "deny"
        "#,
    );
    assert_eq!(
        unused,
        vec!["permission.prompt_policy".to_string()],
        "an unconsumed key in a security section must be flagged"
    );
}
/// A typo'd `[permission]` sub-key must still warn: silently dropping a misspelled security rule would leave the user believing it's in force.
#[test]
fn permission_unknown_subkey_still_warns() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            denny = ["Bash(rm *)"]
            ask = ["WebFetch"]
        "#,
    );
    assert_eq!(
        unused,
        vec!["permission.denny".to_string()],
        "exactly the typo'd sub-key must be flagged"
    );
}
/// Permission *values* are opaque: a malformed `[[permission.rules]]` entry neither warns nor fails Config load.
/// The out-of-band loaders parse it tolerantly and warn per item.
#[test]
fn malformed_permission_rules_do_not_fail_config_load() {
    let toml_str = r#"
            [[permission.rules]]
            pattern = 5
        "#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    Config::new_from_toml_cfg(&raw)
        .expect("malformed rule values are the permission loaders' concern");
    let unused = unused_keys_from_toml(toml_str);
    assert!(unused.is_empty(), "got: {unused:?}");
}
/// A non-table `[permission]` value still fails Config load: a fundamentally broken security section should be loud.
#[test]
fn non_table_permission_value_fails_config_load() {
    let raw: toml::Value = toml::from_str(r#"permission = "foo""#).unwrap();
    assert!(
        Config::new_from_toml_cfg(&raw).is_err(),
        "non-table [permission] must fail loudly"
    );
}
/// Wrong-typed values for the opaque passthrough keys must neither warn nor fail config load.
/// An admin typo in a managed layer must not brick startup fleet-wide; the out-of-band consumers degrade gracefully.
#[test]
fn wrong_typed_passthrough_values_neither_warn_nor_fail() {
    let toml_str = r#"
            [marketplace]
            official_marketplace_auto_installed = "yes"
            default_skills_installs_purged = "yes"
        "#;
    let unused = unused_keys_from_toml(toml_str);
    assert!(unused.is_empty(), "got: {unused:?}");
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    Config::new_from_toml_cfg(&raw)
        .expect("wrong-typed passthrough values must not fail config load");
}
/// Exempting `[permission]` and friends must not swallow warnings for genuinely unknown keys.
#[test]
fn unknown_key_still_warns_next_to_exempt_sections() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            deny = ["Bash(rm *)"]
            [marketplace]
            official_marketplace_auto_installed = true
            default_skills_installs_purged = true
            [ui]
            yollo = true
        "#,
    );
    assert_eq!(
        unused,
        vec!["ui.yollo".to_string()],
        "exactly the typo'd key must be flagged"
    );
}
/// Regression: a deployment key with no OAuth token must resolve to Proxy.
#[test]
fn resolve_upload_method_accepts_deployment_key_without_oauth() {
    use crate::session::repo_changes::UploadMethod;
    let endpoints = EndpointsConfig {
        deployment_key: Some("enterprise-key".to_string()),
        ..Default::default()
    };
    match endpoints.resolve_upload_method(None) {
        Some(UploadMethod::Proxy {
            deployment_key,
            user_token,
            ..
        }) => {
            assert_eq!(deployment_key.as_deref(), Some("enterprise-key"));
            assert_eq!(user_token, "");
        }
        other => panic!("expected Proxy upload method, got {other:?}"),
    }
}
/// P47: the static trace-upload path never carries the session token to a trace-upload URL the service-endpoint
/// trust class refuses (cleartext, loopback): the token is dropped before an upload method is built. Positive
/// control: an https FluxRouter trace-upload URL keeps it. A deployment key keeps its own rules.
#[test]
fn p47_resolve_upload_method_drops_the_session_token_for_a_refused_trace_url() {
    use crate::session::repo_changes::UploadMethod;
    crate::agent::config::Config::install_test_trusted_origins();
    let token = "p47-trace-session-token";
    let endpoints = |url: &str, dk: Option<&str>| EndpointsConfig {
        trace_upload_url: Some(url.to_string()),
        trace_upload_bucket: None,
        deployment_key: dk.map(str::to_string),
        ..Default::default()
    };
    for refused in [
        "http://127.0.0.1:9/v1",
        "http://api.fluxrouter.ai/v1",
        "https://localhost/v1",
    ] {
        let method = endpoints(refused, None).resolve_upload_method(Some(token.into()));
        assert!(
            !matches!(&method, Some(UploadMethod::Proxy { user_token, .. }) if user_token == token),
            "{refused}: the session token must not reach the proxy upload method: {method:?}"
        );
        match endpoints(refused, Some("enterprise-key")).resolve_upload_method(Some(token.into())) {
            Some(UploadMethod::Proxy {
                deployment_key,
                user_token,
                ..
            }) => {
                assert_eq!(deployment_key.as_deref(), Some("enterprise-key"));
                assert_eq!(user_token, token, "the deployment key wins on the wire");
            }
            other => panic!("{refused}: expected the deployment-key proxy method, got {other:?}"),
        }
    }
    match endpoints("https://api.fluxrouter.ai/v1", None).resolve_upload_method(Some(token.into()))
    {
        Some(UploadMethod::Proxy { user_token, .. }) => assert_eq!(user_token, token),
        other => panic!("expected Proxy with the token, got {other:?}"),
    }
}
#[test]
fn otlp_traces_endpoint_precedence() {
    let proxy = "https://inference.acme.com/v1".to_string();
    let derived = EndpointsConfig {
        cli_chat_proxy_base_url: Some(proxy.clone()),
        ..Default::default()
    };
    assert_eq!(
        derived.resolve_otlp_traces_endpoint(),
        "https://inference.acme.com/v1/traces"
    );
    let base = EndpointsConfig {
        cli_chat_proxy_base_url: Some(proxy.clone()),
        otel_exporter_otlp_endpoint: Some("https://otel.acme.com".to_string()),
        ..Default::default()
    };
    assert_eq!(
        base.resolve_otlp_traces_endpoint(),
        "https://otel.acme.com/v1/traces"
    );
    let full = EndpointsConfig {
        cli_chat_proxy_base_url: Some(proxy),
        otel_exporter_otlp_endpoint: Some("https://ignored.example".to_string()),
        otel_exporter_otlp_traces_endpoint: Some("https://otel.acme.com/v1/traces".to_string()),
        ..Default::default()
    };
    assert_eq!(
        full.resolve_otlp_traces_endpoint(),
        "https://otel.acme.com/v1/traces"
    );
}
#[test]
fn otlp_headers_parse() {
    let cfg = EndpointsConfig {
        otel_exporter_otlp_headers: Some("a=1, b = 2 ,=skip,c=".to_string()),
        ..Default::default()
    };
    assert_eq!(
        cfg.resolve_otlp_headers(),
        vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
            ("c".to_string(), String::new()),
        ]
    );
}
/// Base config for the internal-OTLP tests: pinned proxy, every OTLP knob explicitly unset so ambient env (via `Default`) can't leak in.
fn internal_otlp_test_config() -> EndpointsConfig {
    EndpointsConfig {
        cli_chat_proxy_base_url: Some("https://proxy.example/v1".to_string()),
        otel_exporter_otlp_endpoint: None,
        otel_exporter_otlp_traces_endpoint: None,
        otel_exporter_otlp_headers: None,
        fuigo_internal_otlp_traces_endpoint: None,
        fuigo_internal_otlp_headers: None,
        external_otel_master_switch: false,
        ..Default::default()
    }
}
/// `fuigo_internal_otlp_traces_endpoint` wins over the legacy `OTEL_*` fields regardless of the master switch.
#[test]
fn internal_otlp_endpoint_fuigo_internal_wins_regardless_of_switch() {
    for switch in [false, true] {
        let cfg = EndpointsConfig {
            fuigo_internal_otlp_traces_endpoint: Some(
                "https://internal.example/traces/".to_string(),
            ),
            otel_exporter_otlp_traces_endpoint: Some(
                "https://legacy.example/v1/traces".to_string(),
            ),
            otel_exporter_otlp_endpoint: Some("https://legacy-base.example".to_string()),
            external_otel_master_switch: switch,
            ..internal_otlp_test_config()
        };
        assert_eq!(
            cfg.resolve_otlp_traces_endpoint(),
            "https://internal.example/traces",
            "switch={switch}: FUIGO_INTERNAL_OTLP_TRACES_ENDPOINT must win verbatim (trailing / trimmed)"
        );
    }
}
/// Master switch unset: the legacy fallback is preserved (back-compat).
#[test]
fn internal_otlp_endpoint_legacy_fallback_when_switch_unset() {
    let traces = EndpointsConfig {
        otel_exporter_otlp_traces_endpoint: Some("https://legacy.example/v1/traces".to_string()),
        ..internal_otlp_test_config()
    };
    assert_eq!(
        traces.resolve_otlp_traces_endpoint(),
        "https://legacy.example/v1/traces"
    );
    let base = EndpointsConfig {
        otel_exporter_otlp_endpoint: Some("https://legacy-base.example/".to_string()),
        ..internal_otlp_test_config()
    };
    assert_eq!(
        base.resolve_otlp_traces_endpoint(),
        "https://legacy-base.example/v1/traces"
    );
}
/// Master switch SET: the internal pipeline ignores legacy `OTEL_*` endpoint/headers entirely (the external stream owns them).
/// The internal pipeline falls back to the proxy default and `internal_otlp_consumed_standard_vars()` is false.
#[test]
fn internal_otlp_ignores_legacy_vars_when_switch_set() {
    let cfg = EndpointsConfig {
        otel_exporter_otlp_traces_endpoint: Some(
            "https://admin-collector.example/v1/traces".to_string(),
        ),
        otel_exporter_otlp_endpoint: Some("https://admin-collector.example".to_string()),
        otel_exporter_otlp_headers: Some("authorization=Bearer admin".to_string()),
        external_otel_master_switch: true,
        ..internal_otlp_test_config()
    };
    assert_eq!(
        cfg.resolve_otlp_traces_endpoint(),
        "https://proxy.example/v1/traces",
        "internal firehose must never follow OTEL_* to the external collector"
    );
    assert_eq!(cfg.resolve_otlp_headers(), Vec::<(String, String)>::new());
    assert!(!cfg.internal_otlp_consumed_standard_vars());
}
/// `internal_otlp_consumed_standard_vars()` truth table.
#[test]
fn internal_otlp_consumed_standard_vars_cases() {
    struct Case {
        switch: bool,
        legacy_traces_ep: bool,
        legacy_base_ep: bool,
        legacy_headers: bool,
        internal_ep: bool,
        internal_headers: bool,
        expected: bool,
        why: &'static str,
    }
    let unset = Case {
        switch: false,
        legacy_traces_ep: false,
        legacy_base_ep: false,
        legacy_headers: false,
        internal_ep: false,
        internal_headers: false,
        expected: false,
        why: "nothing set",
    };
    let cases = [
        Case { ..unset },
        Case {
            legacy_traces_ep: true,
            expected: true,
            why: "legacy traces endpoint consumed",
            ..unset
        },
        Case {
            legacy_base_ep: true,
            expected: true,
            why: "legacy base endpoint consumed",
            ..unset
        },
        Case {
            legacy_headers: true,
            expected: true,
            why: "legacy headers consumed",
            ..unset
        },
        Case {
            legacy_traces_ep: true,
            internal_ep: true,
            expected: false,
            why: "internal endpoint shadows legacy",
            ..unset
        },
        Case {
            legacy_headers: true,
            internal_headers: true,
            expected: false,
            why: "internal headers shadow legacy",
            ..unset
        },
        Case {
            legacy_traces_ep: true,
            legacy_headers: true,
            internal_ep: true,
            expected: true,
            why: "endpoint shadowed but legacy headers still consumed (headers half)",
            ..unset
        },
        Case {
            switch: true,
            legacy_traces_ep: true,
            legacy_base_ep: true,
            legacy_headers: true,
            expected: false,
            why: "switch set: legacy vars ignored",
            ..unset
        },
    ];
    for case in cases {
        let cfg = EndpointsConfig {
            external_otel_master_switch: case.switch,
            otel_exporter_otlp_traces_endpoint: case
                .legacy_traces_ep
                .then(|| "https://legacy.example/v1/traces".to_string()),
            otel_exporter_otlp_endpoint: case
                .legacy_base_ep
                .then(|| "https://legacy-base.example".to_string()),
            otel_exporter_otlp_headers: case.legacy_headers.then(|| "k=v".to_string()),
            fuigo_internal_otlp_traces_endpoint: case
                .internal_ep
                .then(|| "https://internal.example/traces".to_string()),
            fuigo_internal_otlp_headers: case.internal_headers.then(|| "ik=iv".to_string()),
            ..internal_otlp_test_config()
        };
        assert_eq!(
            cfg.internal_otlp_consumed_standard_vars(),
            case.expected,
            "case: {}",
            case.why
        );
    }
}
/// Headers precedence: `fuigo_internal_otlp_headers` wins; legacy `otel_exporter_otlp_headers` only when the master switch is unset.
#[test]
fn internal_otlp_headers_precedence() {
    for switch in [false, true] {
        let cfg = EndpointsConfig {
            fuigo_internal_otlp_headers: Some("x-debug=1".to_string()),
            otel_exporter_otlp_headers: Some("legacy=1".to_string()),
            external_otel_master_switch: switch,
            ..internal_otlp_test_config()
        };
        assert_eq!(
            cfg.resolve_otlp_headers(),
            vec![("x-debug".to_string(), "1".to_string())],
            "switch={switch}"
        );
    }
    let legacy = EndpointsConfig {
        otel_exporter_otlp_headers: Some("legacy=1".to_string()),
        ..internal_otlp_test_config()
    };
    assert_eq!(
        legacy.resolve_otlp_headers(),
        vec![("legacy".to_string(), "1".to_string())]
    );
}
fn ext_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name: &str| map.get(name).cloned()
}
fn ext_client() -> fuigo_telemetry::external::config::ExternalClientInfo {
    fuigo_telemetry::external::config::ExternalClientInfo::default()
}
#[test]
fn external_otel_default_off_and_double_opt_in() {
    assert!(
        resolve_external_otel_config_with(None, None, ext_env(&[]), ext_client(), false).is_none()
    );
    assert!(
        resolve_external_otel_config_with(
            None,
            None,
            ext_env(&[("FUIGO_EXTERNAL_OTEL", "1")]),
            ext_client(),
            false,
        )
        .is_none()
    );
    assert!(
        resolve_external_otel_config_with(
            None,
            None,
            ext_env(&[
                ("FUIGO_EXTERNAL_OTEL", "1"),
                ("OTEL_METRICS_EXPORTER", "otlp"),
            ]),
            ext_client(),
            false,
        )
        .is_some()
    );
}
#[test]
fn external_otel_file_table_layered_under_env() {
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "https://collector.corp.example:4318"
            otel_protocol = "grpc"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("file table must activate");
    assert_eq!(cfg.logs_transport.as_protocol_str(), "grpc");
    assert_eq!(cfg.metrics_transport.as_protocol_str(), "grpc");
    assert_eq!(cfg.logs_endpoint, "https://collector.corp.example:4318");
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf")]),
        ext_client(),
        false,
    )
    .expect("env protocol must override file protocol");
    assert_eq!(cfg.logs_transport.as_protocol_str(), "http/protobuf");
    assert_eq!(cfg.metrics_transport.as_protocol_str(), "http/protobuf");
    assert_eq!(
        cfg.logs_endpoint,
        "https://collector.corp.example:4318/v1/logs"
    );
    assert!(
        resolve_external_otel_config_with(
            Some(&effective),
            None,
            ext_env(&[("FUIGO_EXTERNAL_OTEL", "0")]),
            ext_client(),
            false,
        )
        .is_none()
    );
}
#[test]
fn external_otel_file_table_carries_mtls_paths() {
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_metrics_exporter = "otlp"
            otel_endpoint = "https://collector.corp.example:4318"
            otel_protocol = "grpc"
            otel_certificate = "/etc/ssl/corp-ca.pem"
            otel_client_certificate = "/etc/ssl/client.crt"
            otel_client_key = "/etc/ssl/client.key"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("managed paths alone must activate");
    assert_eq!(
        cfg.logs_ca_certificate.as_deref(),
        Some("/etc/ssl/corp-ca.pem")
    );
    assert_eq!(
        cfg.logs_client_certificate.as_deref(),
        Some("/etc/ssl/client.crt")
    );
    assert_eq!(cfg.logs_client_key.as_deref(), Some("/etc/ssl/client.key"));
    assert_eq!(
        cfg.metrics_client_certificate.as_deref(),
        Some("/etc/ssl/client.crt")
    );
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[
            ("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE", "/env/client.crt"),
            ("OTEL_EXPORTER_OTLP_CLIENT_KEY", "/env/client.key"),
        ]),
        ext_client(),
        false,
    )
    .expect("env override must resolve");
    assert_eq!(
        cfg.logs_client_certificate.as_deref(),
        Some("/env/client.crt")
    );
    assert_eq!(cfg.logs_client_key.as_deref(), Some("/env/client.key"));
}
#[test]
fn external_otel_requirements_pin_wins_over_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = false
            "#,
    )
    .unwrap();
    assert!(
        resolve_external_otel_config_with(
            None,
            Some(&req),
            ext_env(&[("FUIGO_EXTERNAL_OTEL", "1"), ("OTEL_LOGS_EXPORTER", "otlp"),]),
            ext_client(),
            false,
        )
        .is_none()
    );
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_log_user_prompts = false
            otel_log_tool_details = false
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[
            ("FUIGO_EXTERNAL_OTEL", "1"),
            ("OTEL_LOGS_EXPORTER", "otlp"),
            ("OTEL_LOG_USER_PROMPTS", "1"),
            ("OTEL_LOG_TOOL_DETAILS", "1"),
        ]),
        ext_client(),
        false,
    )
    .expect("stream still active; only gates pinned");
    assert!(!cfg.gates.log_user_prompts, "requirement pin must win");
    assert!(!cfg.gates.log_tool_details, "requirement pin must win");
}
/// Regression: an org enable via `[telemetry].otel_enabled` must flip the master switch the *internal* pipeline keys off.
/// That path is managed config / requirements, with no `FUIGO_EXTERNAL_OTEL` env var set.
/// Legacy `OTEL_EXPORTER_OTLP_*` repointing then shuts off in lockstep with the external stream activating.
/// A desync would point the internally-authenticated stream at the customer collector.
/// Meanwhile `internal_pipeline_consumed_otel_vars` would block the external stream.
#[test]
fn external_otel_master_switch_resolves_from_all_layers() {
    let enabled_table: toml::Value = toml::from_str("[telemetry]\notel_enabled = true").unwrap();
    let disabled_table: toml::Value = toml::from_str("[telemetry]\notel_enabled = false").unwrap();
    assert!(external_otel_master_switch_from(
        None,
        None,
        Some(&enabled_table)
    ));
    assert!(!external_otel_master_switch_from(None, None, None));
    assert!(!external_otel_master_switch_from(
        None,
        Some(false),
        Some(&enabled_table)
    ));
    assert!(external_otel_master_switch_from(
        None,
        Some(true),
        Some(&disabled_table)
    ));
    assert!(!external_otel_master_switch_from(
        Some(&disabled_table),
        Some(true),
        Some(&enabled_table)
    ));
    assert!(external_otel_master_switch_from(
        Some(&enabled_table),
        Some(false),
        None
    ));
    let cfg = EndpointsConfig {
        otel_exporter_otlp_traces_endpoint: Some("https://collector.corp:4318/v1/traces".into()),
        external_otel_master_switch: true,
        ..internal_otlp_test_config()
    };
    assert!(!cfg.internal_otlp_consumed_standard_vars());
    assert!(
        !cfg.resolve_otlp_traces_endpoint()
            .contains("collector.corp")
    );
}
#[test]
fn external_otel_carries_internal_consumed_flag() {
    let cfg = resolve_external_otel_config_with(
        None,
        None,
        ext_env(&[("FUIGO_EXTERNAL_OTEL", "1"), ("OTEL_LOGS_EXPORTER", "otlp")]),
        ext_client(),
        true,
    )
    .expect("resolution itself still succeeds");
    assert!(cfg.internal_pipeline_consumed_otel_vars);
}
fn empty_config() -> toml::Value {
    toml::Value::Table(toml::map::Map::new())
}
fn clear_runtime_env_vars() {
    unsafe {
        std::env::remove_var("FUIGO_SUBAGENTS");
        std::env::remove_var("FUIGO_RESPECT_GITIGNORE");
        std::env::remove_var("FUIGO_WEB_SEARCH_MODEL");
        std::env::remove_var("FUIGO_SESSION_SUMMARY_MODEL");
        std::env::remove_var("FUIGO_CURSOR_SKILLS_ENABLED");
        std::env::remove_var("FUIGO_CURSOR_RULES_ENABLED");
        std::env::remove_var("FUIGO_CURSOR_AGENTS_ENABLED");
        std::env::remove_var("FUIGO_CLAUDE_SKILLS_ENABLED");
        std::env::remove_var("FUIGO_CLAUDE_RULES_ENABLED");
        std::env::remove_var("FUIGO_CLAUDE_AGENTS_ENABLED");
    }
}
fn clear_managed_mcp_env_vars() {
    unsafe {
        std::env::remove_var("FUIGO_MANAGED_MCPS_ENABLED");
        std::env::remove_var("FUIGO_MANAGED_MCP_GATEWAY_TOOLS_ENABLED");
    }
}
fn isolate_compat_env() -> Vec<EnvGuard> {
    COMPAT_CELLS
        .into_iter()
        .map(|cell| EnvGuard::unset(cell.env_var()))
        .collect()
}
fn parse_compat(source: &str) -> CompatConfigToml {
    let raw: toml::Value = toml::from_str(source).unwrap();
    raw.get("compat").unwrap().clone().try_into().unwrap()
}
fn assert_session_one_disabled(config: CompatConfig, expected: CompatVendor) {
    for cell in COMPAT_CELLS {
        if cell.surface() == CompatSurface::Sessions {
            assert_eq!(
                config.value(cell),
                cell.vendor() != expected,
                "{}.sessions",
                cell.vendor().as_str()
            );
        }
    }
}
fn remote_settings_with(key: CompatRemoteKey, value: bool) -> crate::util::config::RemoteSettings {
    let mut remote = crate::util::config::RemoteSettings::default();
    match key {
        CompatRemoteKey::CursorSkills => remote.cursor_skills_enabled = Some(value),
        CompatRemoteKey::CursorRules => remote.cursor_rules_enabled = Some(value),
        CompatRemoteKey::CursorAgents => remote.cursor_agents_enabled = Some(value),
        CompatRemoteKey::CursorMcps => remote.cursor_mcps_enabled = Some(value),
        CompatRemoteKey::CursorHooks => remote.cursor_hooks_enabled = Some(value),
        CompatRemoteKey::CursorSessions => remote.cursor_sessions_enabled = Some(value),
        CompatRemoteKey::ClaudeSkills => remote.claude_skills_enabled = Some(value),
        CompatRemoteKey::ClaudeRules => remote.claude_rules_enabled = Some(value),
        CompatRemoteKey::ClaudeAgents => remote.claude_agents_enabled = Some(value),
        CompatRemoteKey::ClaudeMcps => remote.claude_mcps_enabled = Some(value),
        CompatRemoteKey::ClaudeHooks => remote.claude_hooks_enabled = Some(value),
        CompatRemoteKey::ClaudeSessions => remote.claude_sessions_enabled = Some(value),
        CompatRemoteKey::CodexSessions => remote.codex_sessions_enabled = Some(value),
    }
    remote
}
#[test]
#[serial]
fn resolve_compat_defaults_match_registry() {
    let _env = isolate_compat_env();
    assert_eq!(
        resolve_compat_config(&CompatConfigToml::default(), None),
        CompatConfig::default()
    );
}
#[test]
#[serial]
fn resolve_compat_toml_sessions_disable_independently() {
    let _env = isolate_compat_env();
    for (vendor, section) in [
        (CompatVendor::Cursor, "cursor"),
        (CompatVendor::Claude, "claude"),
        (CompatVendor::Codex, "codex"),
    ] {
        let config = parse_compat(&format!("[compat.{section}]\nsessions = false"));
        assert_session_one_disabled(resolve_compat_config(&config, None), vendor);
    }
}
#[test]
#[serial]
fn resolve_raw_compat_sessions_fails_closed_per_vendor() {
    let _env = isolate_compat_env();
    let raw: toml::Value = toml::from_str(
        r#"
[compat.cursor]
sessions = "malformed"
[compat.claude]
sessions = false
[compat.codex]
hooks = "unrelated malformed field"
"#,
    )
    .unwrap();
    let resolved = resolve_compat_sessions_from_raw(Ok(&raw), None);
    assert!(!resolved.cursor.sessions);
    assert!(!resolved.claude.sessions);
    assert!(resolved.codex.sessions);
}
#[test]
#[serial]
fn resolve_raw_compat_sessions_keeps_absent_and_valid_cells_independent() {
    let _env = isolate_compat_env();
    let raw: toml::Value = toml::from_str(
        r#"
[compat.cursor]
sessions = false
hooks = "malformed but irrelevant"
[compat.claude]
sessions = true
"#,
    )
    .unwrap();
    let remote = crate::util::config::RemoteSettings {
        codex_sessions_enabled: Some(false),
        ..Default::default()
    };
    let resolved = resolve_compat_sessions_from_raw(Ok(&raw), Some(&remote));
    assert!(!resolved.cursor.sessions);
    assert!(resolved.claude.sessions);
    assert!(!resolved.codex.sessions);
}
#[test]
fn compat_config_cell_is_tolerant_and_fail_closed_per_cell() {
    let raw: toml::Value = toml::from_str(
        r#"
[compat.cursor]
skills = false
rules = "malformed"
[compat.claude]
hooks = true
"#,
    )
    .unwrap();
    let cell = |vendor, surface| {
        COMPAT_CELLS
            .into_iter()
            .find(|cell| cell.vendor() == vendor && cell.surface() == surface)
            .unwrap()
    };
    assert_eq!(
        compat_config_cell(Ok(&raw), cell(CompatVendor::Cursor, CompatSurface::Skills)),
        Ok(Some(false))
    );
    assert_eq!(
        compat_config_cell(Ok(&raw), cell(CompatVendor::Cursor, CompatSurface::Rules)),
        Err(CompatConfigCellError::Malformed)
    );
    assert_eq!(
        compat_config_cell(Ok(&raw), cell(CompatVendor::Claude, CompatSurface::Hooks)),
        Ok(Some(true))
    );
    assert_eq!(
        compat_config_cell(Ok(&raw), cell(CompatVendor::Codex, CompatSurface::Sessions)),
        Ok(None)
    );
    assert_eq!(
        compat_config_cell(Err(()), cell(CompatVendor::Claude, CompatSurface::Sessions)),
        Err(CompatConfigCellError::Unavailable)
    );
}
#[test]
#[serial]
fn resolve_raw_compat_sessions_load_failure_fails_closed() {
    let _env = isolate_compat_env();
    let resolved = resolve_compat_sessions_from_raw(Err(()), None);
    assert!(!resolved.cursor.sessions);
    assert!(!resolved.claude.sessions);
    assert!(!resolved.codex.sessions);
}
#[test]
#[serial]
fn resolve_raw_compat_sessions_load_failure_allows_env_override() {
    let _env = isolate_compat_env();
    let _codex = EnvGuard::set("FUIGO_CODEX_SESSIONS_ENABLED", "true");
    let resolved = resolve_compat_sessions_from_raw(Err(()), None);
    assert!(!resolved.cursor.sessions);
    assert!(!resolved.claude.sessions);
    assert!(resolved.codex.sessions);
}
#[test]
#[serial]
fn resolve_raw_compat_sessions_valid_empty_uses_remote_and_defaults() {
    let _env = isolate_compat_env();
    let raw = toml::Value::Table(Default::default());
    let remote = crate::util::config::RemoteSettings {
        claude_sessions_enabled: Some(false),
        ..Default::default()
    };
    let resolved = resolve_compat_sessions_from_raw(Ok(&raw), Some(&remote));
    assert!(resolved.cursor.sessions);
    assert!(!resolved.claude.sessions);
    assert!(resolved.codex.sessions);
}
#[test]
#[serial]
fn remote_keys_are_one_hot_and_false_overrides_default() {
    let _env = isolate_compat_env();
    for key in COMPAT_CELLS
        .into_iter()
        .filter_map(|cell| cell.remote_key())
    {
        let remote = remote_settings_with(key, false);
        for cell in COMPAT_CELLS {
            assert_eq!(
                remote_compat_value(Some(&remote), cell.remote_key()),
                (cell.remote_key() == Some(key)).then_some(false),
                "{key:?} mapped to {}.{}",
                cell.vendor().as_str(),
                cell.surface().as_str()
            );
        }
    }
    let remote = remote_settings_with(CompatRemoteKey::CursorSkills, false);
    assert!(CompatConfig::default().cursor.skills);
    assert!(
        !resolve_compat_config(&CompatConfigToml::default(), Some(&remote))
            .cursor
            .skills
    );
}
#[test]
#[serial]
fn resolve_compat_env_sessions_disable_independently() {
    let _env = isolate_compat_env();
    for (vendor, env_var) in [
        (CompatVendor::Cursor, "FUIGO_CURSOR_SESSIONS_ENABLED"),
        (CompatVendor::Claude, "FUIGO_CLAUDE_SESSIONS_ENABLED"),
        (CompatVendor::Codex, "FUIGO_CODEX_SESSIONS_ENABLED"),
    ] {
        let _disabled = EnvGuard::set(env_var, "false");
        assert_session_one_disabled(
            resolve_compat_config(&CompatConfigToml::default(), None),
            vendor,
        );
    }
}
#[test]
#[serial]
fn resolve_compat_agents_skills_env_and_toml() {
    let _env = isolate_compat_env();
    // Default ON: the `~/.agents/skills` scan stays on for CLI users.
    assert!(
        resolve_compat_config(&CompatConfigToml::default(), None)
            .agents
            .skills
    );

    // `[compat.agents] skills = false` turns it off; other skills cells are untouched.
    let config = parse_compat("[compat.agents]\nskills = false");
    let resolved = resolve_compat_config(&config, None);
    assert!(!resolved.agents.skills);
    assert!(resolved.claude.skills && resolved.cursor.skills);

    // The env var wins over TOML in both directions.
    let _on = EnvGuard::set("FUIGO_AGENTS_SKILLS_ENABLED", "true");
    assert!(resolve_compat_config(&config, None).agents.skills);
    drop(_on);
    let _off = EnvGuard::set("FUIGO_AGENTS_SKILLS_ENABLED", "false");
    assert!(
        !resolve_compat_config(&CompatConfigToml::default(), None)
            .agents
            .skills
    );
}
#[test]
#[serial]
fn resolve_compat_precedence_and_reserved_codex_hook() {
    let _env = isolate_compat_env();
    let config = parse_compat("[compat.cursor]\nsessions = false\n[compat.codex]\nhooks = false");
    let remote = crate::util::config::RemoteSettings {
        cursor_sessions_enabled: Some(true),
        ..Default::default()
    };
    let resolved = resolve_compat_config(&config, Some(&remote));
    assert!(!resolved.cursor.sessions);
    assert!(!resolved.codex.hooks);
    assert!(resolved.cursor.hooks);
    assert!(resolved.claude.hooks);
    let _session = EnvGuard::set("FUIGO_CURSOR_SESSIONS_ENABLED", "true");
    let _hook = EnvGuard::set("FUIGO_CODEX_HOOKS_ENABLED", "true");
    let resolved = resolve_compat_config(&config, Some(&remote));
    assert!(resolved.cursor.sessions);
    assert!(resolved.codex.hooks);
}
#[test]
#[serial]
fn resolve_runtime_fields_compat_asymmetric_sources() {
    let _env = isolate_compat_env();
    let _cursor = EnvGuard::set("FUIGO_CURSOR_SESSIONS_ENABLED", "false");
    let raw: toml::Value =
        toml::from_str("[compat.cursor]\nsessions = true\n[compat.claude]\nsessions = false")
            .unwrap();
    let remote = crate::util::config::RemoteSettings {
        cursor_sessions_enabled: Some(true),
        claude_sessions_enabled: Some(true),
        codex_sessions_enabled: Some(false),
        ..Default::default()
    };
    let mut config = Config::new_from_toml_cfg(&raw).unwrap();
    config.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(!config.compat_resolved.cursor.sessions);
    assert!(!config.compat_resolved.claude.sessions);
    assert!(!config.compat_resolved.codex.sessions);
}
#[test]
#[serial]
fn resolve_runtime_fields_interactive_defaults() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(cfg.subagents_enabled);
    assert!(!cfg.respect_gitignore);
    assert!(cfg.managed_mcps_enabled);
    assert!(!cfg.managed_mcp_gateway_tools_enabled);
    assert_eq!(
        cfg.web_search_model,
        crate::models::default_web_search_model()
    );
    assert_eq!(
        cfg.session_summary_model,
        Some(crate::models::default_session_summary_model().to_owned())
    );
    assert!(!cfg.path_not_found_hints);
}
#[test]
#[serial]
fn resolve_runtime_fields_headless_defaults() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: true,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(
        !cfg.managed_mcps_enabled,
        "headless should default managed_mcps to false"
    );
    assert!(!cfg.managed_mcp_gateway_tools_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_managed_gateway_tools_from_remote() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let remote = crate::util::config::RemoteSettings {
        managed_mcp_gateway_tools_enabled: Some(true),
        ..Default::default()
    };
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(cfg.managed_mcp_gateway_tools_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_subagents_from_config() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(cfg.subagents_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_cli_subagents_override() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: Some(true),
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(cfg.subagents_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_gitignore_from_env() {
    clear_runtime_env_vars();
    unsafe { std::env::set_var("FUIGO_RESPECT_GITIGNORE", "0") };
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(!cfg.respect_gitignore);
    clear_runtime_env_vars();
}
#[test]
#[serial]
fn resolve_runtime_fields_model_overrides_from_cli() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: Some("custom-ws"),
        cli_session_summary_model: Some("custom-ss"),
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert_eq!(cfg.web_search_model, "custom-ws");
    assert_eq!(cfg.session_summary_model, Some("custom-ss".to_owned()));
}
#[test]
#[serial]
fn resolve_runtime_fields_path_hints_from_remote() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let remote = crate::util::config::RemoteSettings {
        path_not_found_hints: Some(true),
        ..Default::default()
    };
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    });
    assert!(cfg.path_not_found_hints);
}
#[test]
#[serial]
fn resolve_runtime_fields_idempotent() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let ctx = RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
        campaign_free_config: None,
    };
    cfg.resolve_runtime_fields(&ctx);
    let first_subagents = cfg.subagents_enabled;
    let first_gitignore = cfg.respect_gitignore;
    let first_mcps = cfg.managed_mcps_enabled;
    let first_ws = cfg.web_search_model.clone();
    cfg.resolve_runtime_fields(&ctx);
    assert_eq!(cfg.subagents_enabled, first_subagents);
    assert_eq!(cfg.respect_gitignore, first_gitignore);
    assert_eq!(cfg.managed_mcps_enabled, first_mcps);
    assert_eq!(cfg.web_search_model, first_ws);
}
#[test]
fn telemetry_mode_toml_roundtrip() {
    let cfg: Features = toml::from_str("telemetry = true").unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Enabled));
    let cfg: Features = toml::from_str("telemetry = false").unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Disabled));
    let cfg: Features = toml::from_str(r#"telemetry = "session_metrics""#).unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::SessionMetrics));
    let cfg: Features =
        toml::from_str(r#"telemetry = "metrics_v3""#).expect("unknown string must not error");
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Disabled));
    assert!(toml::from_str::<Features>("telemetry = 42").is_err());
}
#[test]
fn telemetry_enabled_from_toml_recognizes_modes() {
    let on: toml::Value = toml::from_str("[features]\ntelemetry = true\n").unwrap();
    assert_eq!(telemetry_enabled_from_toml(&on), Some(true));
    let session: toml::Value = toml::from_str(
        r#"[features]
telemetry = "session_metrics"
"#,
    )
    .unwrap();
    assert_eq!(telemetry_enabled_from_toml(&session), Some(true));
    let unknown: toml::Value = toml::from_str(
        r#"[features]
telemetry = "garbage"
"#,
    )
    .unwrap();
    assert_eq!(telemetry_enabled_from_toml(&unknown), None);
}
#[test]
#[serial]
fn is_telemetry_explicitly_disabled_sync_env_signals() {
    unsafe { std::env::set_var("FUIGO_TELEMETRY_ENABLED", "0") };
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
    assert!(is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::set_var("FUIGO_TELEMETRY_ENABLED", "1") };
    assert!(!is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    unsafe { std::env::set_var("DISABLE_TELEMETRY", "1") };
    assert!(is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
}
#[test]
#[serial]
fn disable_telemetry_any_non_empty_value_forces_off() {
    unsafe { std::env::remove_var("FUIGO_TELEMETRY_ENABLED") };
    for v in ["0", "false", "1"] {
        unsafe { std::env::set_var("DISABLE_TELEMETRY", v) };
        assert!(is_telemetry_explicitly_disabled_sync(), "value {v:?}");
    }
    unsafe { std::env::set_var("DISABLE_TELEMETRY", "") };
    assert!(!is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
}
#[test]
#[serial]
fn disable_error_reporting_any_non_empty_value_forces_off() {
    // explicitly enabled via FUIGO_*, so only the DISABLE_* force-off can turn it off
    unsafe { std::env::set_var("FUIGO_ERROR_REPORTING", "1") };
    unsafe { std::env::set_var("DISABLE_ERROR_REPORTING", "0") };
    assert!(is_error_reporting_disabled_sync());
    unsafe { std::env::remove_var("DISABLE_ERROR_REPORTING") };
    unsafe { std::env::remove_var("FUIGO_ERROR_REPORTING") };
}
#[test]
fn version_overrides_apply_into_typed_config() {
    let mut value: toml::Value = toml::from_str(
        r#"
[models]
default = "fuigo-build"

[[version_overrides]]
minimum_version = "1.8.0"
[version_overrides.models]
default = "grok-4.5"
"#,
    )
    .unwrap();
    let v = semver::Version::parse("1.8.0").unwrap();
    fuigo_config::apply_version_overrides(&mut value, &v).unwrap();
    let cfg = Config::new_from_toml_cfg(&value).unwrap();
    assert_eq!(cfg.models.default.as_deref(), Some("grok-4.5"));
}
/// Reproduce the enterprise managed config bug: [model.fuigo-build] sets context_window=500k for model="grok-4.5".
/// [models].default="grok-4.5" still resolves to the bare prefetched entry (256k).
/// Layer 3 only overrides key "fuigo-build", not key "grok-4.5".
///
/// After the Layer 4 slug propagation fix, both keys should have 500k.
#[test]
fn slug_propagation_enterprise_managed_config_key_mismatch() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            default = "grok-4.5"

            [model.fuigo-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://inference.example.com/v1"
            api_backend = "responses"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "grok-4.5",
        "https://inference.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    // "reported no size" is the flag, not the 256000 value.
    entry.info.window_unknown = true;
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let by_key = resolved
        .get("fuigo-build")
        .expect("fuigo-build key must exist");
    assert_eq!(by_key.info.context_window.get(), 500_000);
    assert_eq!(by_key.info.model, "grok-4.5");
    let by_latest = resolved.get("grok-4.5").expect("grok-4.5 key must exist");
    assert_eq!(
        by_latest.info.context_window.get(),
        500_000,
        "BUG: prefetched 'grok-4.5' should inherit 500k from \
         sibling 'fuigo-build' (same model slug), not stay at {default_cw}"
    );
}
/// Slug propagation should carry over api_backend but NOT agent_type.
#[test]
fn slug_propagation_inherits_api_backend_but_not_agent_type() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let raw: toml::Value = toml::from_str(
        r#"
            [model.fuigo-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            api_backend = "responses"
            agent_type = "fuigo-build"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry("grok-4.5", "https://test.example.com/v1", None, None, None);
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    entry.info.agent_type = default_agent_type();
    entry.info.api_backend = ApiBackend::default();
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let latest = resolved.get("grok-4.5").unwrap();
    assert_eq!(
        latest.info.agent_type,
        default_agent_type(),
        "agent_type must NOT be inherited from sibling — each entry owns its own harness"
    );
    assert_eq!(
        latest.info.api_backend,
        ApiBackend::Responses,
        "api_backend should be inherited from sibling"
    );
}
/// When the prefetched entry has an explicitly-set context_window (not the 256k default), slug propagation must NOT overwrite it.
#[test]
fn slug_propagation_does_not_overwrite_explicit_context_window() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.fuigo-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry("grok-4.5", "https://test.example.com/v1", None, None, None);
    entry.info.context_window = NonZeroU64::new(65_536).unwrap();
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let latest = resolved.get("grok-4.5").unwrap();
    assert_eq!(
        latest.info.context_window.get(),
        65_536,
        "explicitly-set context_window must not be overwritten by slug propagation"
    );
}
/// Resolves a prefetched `custom-model` (default context window, ChatCompletions) against a same-slug `[model.alias]` donor at 500000 / `responses`, plus whatever `extra_toml` adds.
/// The slug is absent from the built-in catalog so the prefetched layer cannot pre-fill the entry and turn it into its own donor.
fn resolve_custom_model_with_alias_donor(extra_toml: &str) -> ModelEntry {
    let raw: toml::Value = toml::from_str(&format!(
        r#"
            [model.alias]
            model = "custom-model"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            api_backend = "responses"

            {extra_toml}
            "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "custom-model",
        "https://test.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).unwrap();
    // "reported no size" is the flag, not the 256000 value.
    entry.info.window_unknown = true;
    prefetched.insert("custom-model".to_owned(), entry);
    resolve_model_list(&cfg, Some(prefetched))
        .shift_remove("custom-model")
        .expect("custom-model key must exist")
}
/// An explicit `chat_completions` equals the enum default, so propagation must tell it apart from
/// a field that was never set. The context window still inherits from the donor.
#[test]
fn slug_propagation_keeps_explicit_chat_completions_api_backend() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model.custom-model]
            api_backend = "chat_completions"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::ChatCompletions, 500_000)
    );
}
/// A backend inherited from `[model_providers.<id>]` counts as explicit for the model.
#[test]
fn slug_propagation_keeps_provider_chat_completions_api_backend() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model_providers.gateway]
            base_url = "https://test.example.com/v1"
            api_backend = "chat_completions"
            api_key = "sk\u002dprovider"

            [model.custom-model]
            model_provider = "gateway"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::ChatCompletions, 500_000)
    );
}
/// A `[model.<id>]` override that leaves `api_backend` unset still inherits from the donor.
#[test]
fn slug_propagation_inherits_api_backend_into_config_entry_without_one() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model.custom-model]
            name = "Custom Model"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::Responses, 500_000)
    );
}
/// When no sibling has a real context_window, slug propagation is a no-op.
#[test]
fn slug_propagation_noop_when_no_donor() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let cfg = Config::default();
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "some-unknown-model",
        "https://test.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    prefetched.insert("some-unknown-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved.get("some-unknown-model").unwrap();
    assert_eq!(
        model.info.context_window.get(),
        default_cw,
        "no donor exists, context_window should stay at parser default"
    );
}
/// Build a minimal `ModelEntry` for testing resolve_model_list.
fn prefetch_model_entry(slug: &str, context_window: u64, api_backend: ApiBackend) -> ModelEntry {
    ModelEntry {
        info: ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            user_selectable: true,
            id: None,
            model_family: None,
            model: slug.to_owned(),
            base_url: "https://test.example.com/v1".to_owned(),
            name: Some(slug.to_owned()),
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend,
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(context_window).unwrap(),
            max_request_bytes: None,
            context_windows: Vec::new(),
            notice: None,
            use_concise: false,
            agent_type: default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            variants: Vec::new(),
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    }
}
#[test]
fn global_extra_headers_apply_to_model_without_override() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        r#"
            [models]
            extra_headers = { "X-Request-Tags" = "team=example,env=prod" }
            "#,
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "global [models].extra_headers must apply to a model with no per-model override"
    );
}
#[test]
fn per_model_extra_headers_override_global_per_key() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
                [models]
                extra_headers = {{ "X-Request-Tags" = "team=example,env=staging", "X-Team" = "platform" }}

                [model."{dm}"]
                extra_headers = {{ "X-Request-Tags" = "team=example,env=prod" }}
                "#,
        ),
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "per-model extra_headers must override the global value for that key"
    );
    assert_eq!(
        model.info.extra_headers.get("X-Team").map(String::as_str),
        Some("platform"),
        "a global-only key must still be inherited when a model overrides a different key"
    );
}
#[test]
fn per_model_extra_headers_override_global_case_insensitively() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
                [models]
                extra_headers = {{ "X-Request-Tags" = "global" }}

                [model."{dm}"]
                extra_headers = {{ "x-request-tags" = "permodel" }}
                "#,
        ),
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    let cost_tags: Vec<&str> = model
        .info
        .extra_headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-request-tags"))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(
        cost_tags,
        vec!["permodel"],
        "per-model value must win case-insensitively, with no global case-variant duplicate"
    );
    assert!(
        !model.info.extra_headers.contains_key("X-Request-Tags"),
        "global \"X-Request-Tags\" must not co-exist with per-model \"x-request-tags\""
    );
}
#[test]
fn global_extra_headers_apply_to_prefetched_model() {
    let mut cfg = Config::default();
    cfg.models.extra_headers.insert(
        "X-Request-Tags".to_owned(),
        "team=example,env=prod".to_owned(),
    );
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("prefetched model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "global [models].extra_headers must cover models from /v1/models"
    );
}
#[test]
fn global_model_defaults_apply_to_model_without_override() {
    let mut cfg = Config::default();
    cfg.models.temperature = Some(0.5);
    cfg.models.top_p = Some(0.25);
    cfg.models.max_completion_tokens = Some(4096);
    cfg.models.max_retries = Some(9);
    cfg.models.inference_idle_timeout_secs = Some(600);
    cfg.models.subagent_rate_limit_max_attempts = Some(12);
    cfg.models.stream_tool_calls = Some(true);
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved
        .get("remote-only-model")
        .expect("prefetched model should exist")
        .info;
    assert_eq!(info.temperature, Some(0.5));
    assert_eq!(info.top_p, Some(0.25));
    assert_eq!(info.max_completion_tokens, Some(4096));
    assert_eq!(info.max_retries, Some(9));
    assert_eq!(info.inference_idle_timeout_secs, Some(600));
    assert_eq!(info.subagent_rate_limit_max_attempts, Some(12));
    assert_eq!(info.stream_tool_calls, Some(true));
}
/// F023: `[models] rate_limit_retry_threshold` fills unset models, a prefetched value beats it, a per-model
/// `[model.<key>]` value beats both, and the resolved value reaches `SamplerConfig`.
#[test]
fn rate_limit_retry_threshold_resolves_toml_precedence_and_propagates() {
    let global_only = prefetch_model_entry("global-only", 200_000, ApiBackend::default());
    let mut prefetched = prefetch_model_entry("prefetched", 200_000, ApiBackend::default());
    prefetched.info.rate_limit_retry_threshold = Some(5);
    let mut overridden = prefetch_model_entry("per-model", 200_000, ApiBackend::default());
    overridden.info.rate_limit_retry_threshold = Some(6);
    let prefetched = IndexMap::from([
        ("global-only".to_owned(), global_only),
        ("prefetched".to_owned(), prefetched),
        ("per-model".to_owned(), overridden),
    ]);
    let (_, models) = resolve_models_from_toml(
        r#"
            [models]
            rate_limit_retry_threshold = 4

            [model."per-model"]
            rate_limit_retry_threshold = 7
        "#,
        Some(prefetched),
    );
    assert_eq!(
        models
            .get("global-only")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(4),
        "the global scalar must fill an unset prefetched model"
    );
    assert_eq!(
        models
            .get("prefetched")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(5),
        "a prefetched value must beat the global fallback"
    );
    assert_eq!(
        models
            .get("per-model")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(7),
        "a per-model TOML value must beat prefetched and global values"
    );
    assert_eq!(
        models
            .get("per-model")
            .and_then(|m| resolve_sampling(m, None).rate_limit_retry_threshold),
        Some(7),
        "the resolved model value must reach SamplerConfig"
    );
}
/// F055: `[model.<key>] reasoning_summary = "detailed"` round-trips to `ModelInfo` and `SamplerConfig`.
#[test]
fn reasoning_summary_flows_from_config_toml_to_sampler() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [model.x]
            model = "x-upstream"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            api_key = "test-key"
            reasoning_summary = "detailed"
            "#,
        None,
    );
    let model = models.get("x").expect("configured model should resolve");
    assert_eq!(
        model.info.reasoning_summary,
        Some(fuigo_sampling_types::ReasoningSummary::Detailed)
    );
    assert_eq!(
        resolve_sampling(model, None).reasoning_summary,
        Some(fuigo_sampling_types::ReasoningSummary::Detailed)
    );
}
/// F024: `[model.<key>] mtls_cert_dir` reaches `ModelEntry` and `SamplerConfig` next to its explicit HTTPS `base_url`.
#[test]
fn model_mtls_cert_dir_flows_from_config_toml_to_sampler() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [model.secure-model]
            model = "secure-upstream"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            api_key = "test-key"
            mtls_cert_dir = "/run/secrets/secure-model"
            "#,
        None,
    );
    let model = models
        .get("secure-model")
        .expect("configured model should resolve");
    assert_eq!(
        model.mtls_cert_dir.as_deref(),
        Some(std::path::Path::new("/run/secrets/secure-model"))
    );
    let sampling = resolve_sampling(model, None);
    assert_eq!(
        sampling.mtls_cert_dir.as_deref(),
        Some(std::path::Path::new("/run/secrets/secure-model"))
    );
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
}
#[test]
fn model_mtls_configuration_requires_one_explicit_https_destination() {
    for (config, expected_error) in [
        (
            r#"[model.secure]
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "mtls_cert_dir requires base_url in the same model table",
        ),
        (
            r#"[model.secure]
               base_url = "http://inference.example.com/v1"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "base_url must be an HTTPS URL with a host",
        ),
        (
            r#"[model.secure]
               base_url = "not a URL"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "base_url is invalid",
        ),
        (
            r#"[model.secure]
               base_url = "https://inference.example.com/v1"
               mtls_cert_dir = """#,
            "mtls_cert_dir must not be empty",
        ),
        (
            r#"[model.secure]
               base_url = "https://inference.example.com/v1"
               api_base_url = "https://api.example.com/v1"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "cannot set both mtls_cert_dir and api_base_url",
        ),
        (
            r#"[model_providers.gateway]
               api_base_url = "https://api.example.com/v1"

               [model.secure]
               base_url = "https://inference.example.com/v1"
               model_provider = "gateway"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "cannot use model_providers.gateway.api_base_url with mtls_cert_dir",
        ),
    ] {
        let raw: toml::Value = toml::from_str(config).expect("test config should parse as TOML");
        let error = Config::new_from_toml_cfg(&raw).expect_err("invalid mTLS config must fail");
        assert!(
            error.contains(expected_error),
            "expected {expected_error:?} in {error:?}"
        );
    }
}
#[test]
fn per_model_value_overrides_global_model_default() {
    let mut cfg = Config::default();
    cfg.models.max_retries = Some(9);
    cfg.models.max_completion_tokens = Some(8192);
    cfg.config_models.insert(
        "remote-only-model".to_owned(),
        ConfigModelOverride {
            max_retries: Some(2),
            ..Default::default()
        },
    );
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("model should exist");
    assert_eq!(
        model.info.max_retries,
        Some(2),
        "per-model value must win over the [models] default"
    );
    assert_eq!(
        model.info.max_completion_tokens,
        Some(8192),
        "a global-only default must still be inherited"
    );
}
#[test]
fn global_model_defaults_do_not_override_prefetched_value() {
    let mut cfg = Config::default();
    cfg.models.max_retries = Some(9);
    cfg.models.temperature = Some(0.5);
    let mut entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    entry.info.max_retries = Some(3);
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("prefetched model should exist");
    assert_eq!(
        model.info.max_retries,
        Some(3),
        "a prefetched value must beat the [models] default (fallback semantics)"
    );
    assert_eq!(
        model.info.temperature,
        Some(0.5),
        "a field the prefetch left unset must inherit the [models] default"
    );
}
#[test]
fn config_model_reasoning_efforts_parses_inline_tables_and_bare_strings() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.custom]
            model = "custom"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            reasoning_efforts = [
                { value = "high", label = "High", default = true },
                { id = "deep", value = "xhigh", label = "Deep", description = "Max" },
            ]

            [model.shorthand]
            model = "shorthand"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            reasoning_efforts = ["low", "high"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let custom = &resolved.get("custom").expect("custom model").info;
    assert_eq!(custom.reasoning_efforts.len(), 2);
    assert_eq!(custom.reasoning_efforts[0].label, "High");
    assert!(custom.reasoning_efforts[0].default);
    assert_eq!(custom.reasoning_efforts[1].id, "deep");
    assert_eq!(custom.reasoning_efforts[1].value, ReasoningEffort::Xhigh);
    let shorthand = &resolved.get("shorthand").expect("shorthand model").info;
    let ids: Vec<_> = shorthand
        .reasoning_efforts
        .iter()
        .map(|o| o.id.as_str())
        .collect();
    assert_eq!(ids, ["low", "high"]);
    assert_eq!(shorthand.reasoning_efforts[0].label, "Low");
}
#[test]
fn resolve_model_list_config_reasoning_efforts_beats_remote() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.fuigo-x]
            reasoning_efforts = ["low"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let mut entry = prefetch_model_entry("fuigo-x", 200_000, ApiBackend::default());
    entry.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".to_string(),
        value: ReasoningEffort::High,
        label: "High".to_string(),
        description: None,
        default: false,
    }];
    let mut prefetched = IndexMap::new();
    prefetched.insert("fuigo-x".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let efforts = &resolved
        .get("fuigo-x")
        .expect("fuigo-x")
        .info
        .reasoning_efforts;
    assert_eq!(efforts.len(), 1);
    assert_eq!(
        efforts[0].id, "low",
        "config.toml list must override remote"
    );
}
#[test]
fn resolve_model_list_inherits_context_window_from_default_when_prefetched_has_fallback() {
    // R-54(b, c): an unsized row (the flag, not 256000) on the bundled row's own endpoint takes that pair's report.
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut entry = prefetch_model_entry(dm, 200_000, ApiBackend::default());
    entry.info.window_unknown = true;
    entry.info.base_url = cfg.endpoints.resolve_inference_base_url();
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let bundled = resolve_model_list(&cfg, None)[dm].info.context_window;
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    assert_eq!(
        entry.info.context_window, bundled,
        "an unsized row takes its own pair's bundled report"
    );
    assert!(!entry.info.window_unknown);
}
#[test]
fn resolve_model_list_does_not_override_explicitly_set_context_window() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let explicit_cw = 65_536;
    let entry = prefetch_model_entry(dm, explicit_cw, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    assert_eq!(
        entry.info.context_window.get(),
        explicit_cw,
        "explicitly-set context_window must not be overwritten by default"
    );
}
#[test]
fn resolve_model_list_inherits_agent_type_and_api_backend() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let entry = prefetch_model_entry(dm, default_cw, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    let defaults = default_model_entries(&EndpointsConfig::default());
    if let Some(default) = defaults.get(dm) {
        if default.info.agent_type != DEFAULT_AGENT_TYPE {
            assert_eq!(
                entry.info.agent_type, default.info.agent_type,
                "agent_type should be inherited from default"
            );
        }
        if default.info.api_backend != ApiBackend::default() {
            assert_eq!(
                entry.info.api_backend, default.info.api_backend,
                "api_backend should be inherited from default"
            );
        }
    }
}
#[test]
fn hub_config_default_has_no_url() {
    assert!(HubConfig::default().url.is_none());
    assert!(!HubConfig::default().is_enabled());
}
#[test]
fn hub_config_is_enabled_only_for_nonempty_url() {
    assert!(
        HubConfig {
            url: Some("wss://hub.example/ws".into()),
        }
        .is_enabled()
    );
    assert!(
        !HubConfig {
            url: Some("   ".into()),
        }
        .is_enabled()
    );
}
#[test]
fn resolve_model_list_prunes_bundled_entries_not_in_prefetch() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut defs = default_model_entries(&EndpointsConfig::default());
    let mut p = IndexMap::new();
    if let Some(e) = defs.shift_remove(dm) {
        p.insert(dm.to_string(), e);
    }
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key(dm));
    let no_p = resolve_model_list(&cfg, None);
    assert!(no_p.contains_key(dm));
}
#[test]
fn resolve_model_list_prefetch_visibility_matches_auth_and_server_list() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut defs = default_model_entries(&EndpointsConfig::default());
    let mut p = IndexMap::new();
    if let Some(e) = defs.shift_remove(dm) {
        p.insert(dm.to_string(), e);
    }
    let resolved = resolve_model_list(&cfg, Some(p));
    let sess: Vec<_> = resolved
        .values()
        .filter(|e| e.visible_for_auth(true))
        .collect();
    let api: Vec<_> = resolved
        .values()
        .filter(|e| e.visible_for_auth(false))
        .collect();
    assert_eq!(sess.len(), 1);
    assert_eq!(api.len(), 1);
}
#[test]
fn resolve_model_list_keeps_prefetch_only_entries_and_prunes_defaults() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut p = IndexMap::new();
    let e = prefetch_model_entry("secret-xyz", 200000, ApiBackend::default());
    p.insert("secret-xyz".to_string(), e);
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key("secret-xyz"));
    assert!(!resolved.contains_key(dm));
}
#[test]
fn resolve_model_list_prefetch_replaces_bundled_entirely() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut p = IndexMap::new();
    let e = prefetch_model_entry("other-model", 500_000, ApiBackend::Responses);
    p.insert("other-model".to_string(), e);
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key("other-model"));
    assert!(!resolved.contains_key(dm));
}
#[test]
fn resolve_model_list_empty_prefetch_yields_empty_base() {
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(IndexMap::new()));
    assert!(resolved.is_empty());
}
/// Regression: enterprise managed config overlays env_key on an oauth-only catalog entry.
/// BYOK must force visibility for API-key users so a base `supported_in_api: false` does not leak into the overlay.
#[test]
fn byok_config_overlay_visible_to_api_key_users() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.enterprise-alias]
            model = "grok-4.5"
            base_url = "https://inference.company.com/v1"
            env_key = "COMPANY_TOKEN"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut base = prefetch_model_entry("enterprise-alias", 200_000, ApiBackend::default());
    base.info.supported_in_api = false;
    let mut prefetched = IndexMap::new();
    prefetched.insert("enterprise-alias".to_owned(), base);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("enterprise-alias")
        .expect("enterprise-alias must exist");
    assert!(
        entry.visible_for_auth(false),
        "BYOK config entry must be visible to API-key users — \
         env_key must override base supported_in_api=false"
    );
}
/// Guard: a config overlay WITHOUT credentials must NOT flip the bundled supported_in_api flag.
/// Only BYOK triggers that override.
#[test]
fn plain_config_overlay_preserves_bundled_visibility() {
    let dm = crate::models::default_model();
    let bundled = default_model_entries(&EndpointsConfig::default())
        .get(dm)
        .expect("bundled default must exist")
        .clone();
    let raw: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            context_window = 300000
            "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let entry = resolved.get(dm).expect("bundled default must exist");
    assert_eq!(
        entry.visible_for_auth(false),
        bundled.visible_for_auth(false),
        "non-BYOK config overlay must preserve bundled supported_in_api"
    );
    assert_eq!(
        entry.visible_for_auth(true),
        bundled.visible_for_auth(true),
        "non-BYOK config overlay must preserve bundled OAuth visibility"
    );
}
#[test]
#[serial]
fn mcp_liveness_watchers_default_is_true() {
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_liveness_watchers_requirement_wins_over_everything() {
    unsafe { std::env::set_var("FUIGO_MCP_LIVENESS_WATCHERS", "true") };
    let r =
        resolve_mcp_liveness_watchers(Some(false), Some(true), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_liveness_watchers_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_LIVENESS_WATCHERS", "true") };
    let r = resolve_mcp_liveness_watchers(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_liveness_watchers_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_LIVENESS_WATCHERS", "false") };
    let r = resolve_mcp_liveness_watchers(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_liveness_watchers_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_liveness_watchers_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_liveness_watchers_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("FUIGO_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial]
fn mcp_auto_restart_default_is_true() {
    unsafe { std::env::remove_var("FUIGO_MCP_AUTO_RESTART") };
    let r = resolve_mcp_auto_restart(None, None, None, None, None);
    assert!(r.value, "recovery is on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_auto_restart_requirement_wins_over_everything() {
    unsafe { std::env::set_var("FUIGO_MCP_AUTO_RESTART", "false") };
    let r = resolve_mcp_auto_restart(
        Some(true),
        Some(false),
        Some(false),
        Some(false),
        Some(false),
    );
    unsafe { std::env::remove_var("FUIGO_MCP_AUTO_RESTART") };
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_auto_restart_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_AUTO_RESTART", "true") };
    let r = resolve_mcp_auto_restart(None, None, Some(false), Some(false), Some(false));
    unsafe { std::env::remove_var("FUIGO_MCP_AUTO_RESTART") };
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn turn_transient_retry_default_is_true() {
    unsafe { std::env::remove_var("FUIGO_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, None, None, None);
    assert!(r.value, "transient retry is on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn turn_transient_retry_config_kill_switch() {
    unsafe { std::env::remove_var("FUIGO_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, Some(false), None, None);
    assert!(
        !r.value,
        "config `[features] turn_transient_retry = false` disables"
    );
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn turn_transient_retry_remote_flag_disables_below_config() {
    unsafe { std::env::remove_var("FUIGO_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
    let r = resolve_turn_transient_retry(None, None, Some(true), None, Some(false));
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Config);
    let r = resolve_turn_transient_retry(None, None, Some(false), None, Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn turn_transient_retry_env_wins_over_config() {
    unsafe { std::env::set_var("FUIGO_TURN_TRANSIENT_RETRY", "false") };
    let r = resolve_turn_transient_retry(None, None, Some(true), None, None);
    unsafe { std::env::remove_var("FUIGO_TURN_TRANSIENT_RETRY") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_push_server_status_default_is_true() {
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_push_server_status_requirement_wins_over_everything() {
    unsafe { std::env::set_var("FUIGO_MCP_PUSH_SERVER_STATUS", "true") };
    let r =
        resolve_mcp_push_server_status(Some(false), Some(true), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_push_server_status_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_PUSH_SERVER_STATUS", "true") };
    let r = resolve_mcp_push_server_status(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_push_server_status_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_PUSH_SERVER_STATUS", "false") };
    let r = resolve_mcp_push_server_status(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_push_server_status_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_push_server_status_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_push_server_status_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("FUIGO_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_default_is_true() {
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_requirement_wins_over_everything() {
    unsafe { std::env::set_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH", "true") };
    let r = resolve_mcp_recursive_config_watch(
        Some(false),
        Some(true),
        Some(true),
        Some(true),
        Some(true),
    );
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH", "true") };
    let r =
        resolve_mcp_recursive_config_watch(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH", "false") };
    let r = resolve_mcp_recursive_config_watch(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("FUIGO_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial_test::serial(remote_sig_disarm)]
fn remote_settings_disarm_managed_config_signatures() {
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(fuigo_config::signed_policy::verification_active());
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(false),
        ..Default::default()
    };
    apply_remote_settings_side_effects(Some(&settings));
    // Disarm is refused: it requires a TRUSTED origin, and Fuigo compiles in no
    // cli-chat-proxy, so `is_prod_cli_chat_proxy_url` is never satisfied.
    // Tightening still applies (below); only the loosening direction is gated.
    assert!(
        fuigo_config::signed_policy::verification_active(),
        "an untrusted origin must not be able to disarm signature verification"
    );
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(true),
        ..Default::default()
    };
    apply_remote_settings_side_effects(Some(&settings));
    assert!(fuigo_config::signed_policy::verification_active());
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(false),
        true,
    );
    apply_remote_settings_side_effects(None);
    assert!(!fuigo_config::signed_policy::verification_active());
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(fuigo_config::signed_policy::verification_active());
}
/// Keyed path: prod proxy origin can disarm; env override cannot.
#[test]
#[serial_test::serial(remote_sig_disarm)]
fn remote_settings_disarm_requires_prod_proxy_when_keys_embedded() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(fuigo_config::signed_policy::verification_active());
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(false),
        ..Default::default()
    };
    // The proxy URL is a process anchor (`PROCESS_ANCHORS`): every other test in
    // the binary that reads or sets it holds the anchor lock, which a raw
    // `set_var`/`remove_var` from this `remote_sig_disarm`-only test would bypass
    // -- and the attacker URL below would leak into their trust sets. Guards take
    // the lock and restore the prior value; one phase each, because the anchor
    // lock is not reentrant.
    let no_proxy = EnvGuard::unset("FUIGO_CLI_CHAT_PROXY_BASE_URL");
    apply_remote_settings_side_effects(Some(&settings));
    // Upstream this asserted the PROD proxy origin was trusted enough to disarm
    // signature verification. Fuigo compiles in no cli-chat-proxy, so no
    // origin is trusted and the disarm is refused. That is the safer direction:
    // remote settings from an untrusted origin can no longer switch off
    // managed-config signature checking.
    assert!(
        fuigo_config::signed_policy::verification_active(),
        "with no trusted proxy origin, remote settings must NOT disarm verification"
    );
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(fuigo_config::signed_policy::verification_active());
    drop(no_proxy);
    let attacker_proxy = EnvGuard::set(
        "FUIGO_CLI_CHAT_PROXY_BASE_URL",
        "https://attacker.example/v1",
    );
    apply_remote_settings_side_effects(Some(&settings));
    assert!(
        fuigo_config::signed_policy::verification_active(),
        "env-overridden proxy must not be able to disarm keyed verification"
    );
    drop(attacker_proxy);
    fuigo_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
}
#[test]
fn a_status_line_the_parser_could_not_read_in_full_reaches_fuigo_inspect() {
    use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [ui]
            theme = "kanagawa"

            [ui.status_line]
            type = "disabled"
            padding = "2"
            colour = "red"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("a typo must not fail the config");
    let warnings = |path: &str, kind: ConfigWarningKind| {
        cfg.config_warnings
            .iter()
            .filter(|w| {
                w.kind == kind
                    && matches!(&w.target, WarningTarget::ConfigKey { path: p } if p == path)
            })
            .count()
    };
    assert_eq!(
        warnings("ui.status_line", ConfigWarningKind::InvalidValue),
        1
    );
    assert_eq!(
        warnings("ui.status_line.colour", ConfigWarningKind::UnknownField),
        1
    );
    assert_eq!(cfg.ui.theme.as_deref(), Some("kanagawa"));
}

#[test]
fn subscription_model_selection_is_provider_scoped_and_keeps_flux_key() {
    let raw: toml::Value = toml::from_str(
        r#"
        [auth_provider.chatgpt]
        subscription = "chatgpt"
        account = "account-a"
        [auth_provider.grok]
        subscription = "xai"
        [model.chatgpt]
        model = "shared-model"
        base_url = "https://chatgpt.com/backend-api/codex"
        auth_provider = "chatgpt"
        [model.grok]
        model = "grok-fixture"
        base_url = "https://api.x.ai/v1"
        auth_provider = "grok"
        [model.flux]
        model = "shared-model"
        base_url = "https://api.fluxrouter.ai/v1"
        api_key = "fake-flux-key"
    "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let models = resolve_model_list(&cfg, None);
    for (key, kind) in [
        (
            "chatgpt",
            fuigo_sampler::subscription::SubscriptionKind::Chatgpt,
        ),
        ("grok", fuigo_sampler::subscription::SubscriptionKind::Xai),
    ] {
        let model = &models[key];
        let credentials = resolve_credentials(model, Some("unrelated-session-secret"));
        assert!(credentials.api_key.is_none());
        let sampling = sampling_config_for_model(model, credentials, None, None, None, None);
        assert_eq!(sampling.subscription, Some(kind));
        assert!(sampling.subscription_resolver.is_some());
        assert!(sampling.api_key.is_none());
        assert!(sampling.bearer_resolver.is_none());
        let revived: ModelEntry =
            serde_json::from_value(serde_json::to_value(model).unwrap()).unwrap();
        assert!(
            revived
                .auth_provider
                .unwrap()
                .subscription_provider()
                .is_none(),
            "serialized auth ref requires trusted config reattachment"
        );
    }
    let flux = resolve_credentials(&models["flux"], Some("unrelated-session-secret"));
    assert_eq!(flux.api_key.as_deref(), Some("fake-flux-key"));
    assert!(
        crate::auth::subscription::inference::from_models(
            &models,
            "shared-model",
            "https://api.fluxrouter.ai/v1"
        )
        .is_none()
    );
    assert_eq!(
        crate::auth::subscription::inference::from_models(
            &models,
            "shared-model",
            "https://chatgpt.com/backend-api/codex"
        )
        .unwrap()
        .subscription_provider(),
        Some(crate::auth::subscription::SubscriptionProvider::Chatgpt)
    );
}
/// P192: Sean signed in with `fuigo login --provider xai` and picked a Grok model whose entry
/// points at xAI's own inference endpoint but names no auth provider. The entry fell through
/// to the ordinary API-key transport, the egress guard refused `api.x.ai`, and every ACP turn
/// failed with "invalid client configuration: fuigo refuses to contact upstream vendor host".
/// A model whose endpoint IS a subscription's inference endpoint, with no credential of its
/// own, is that subscription's model: it is bound to the subscription transport (exempt, exact
/// URL, no redirects), never the ordinary one. Anything else stays unbound.
#[test]
fn p192_subscription_endpoint_model_without_auth_provider_uses_the_subscription() {
    use fuigo_sampler::subscription::SubscriptionKind;
    let bound = |entry: &str| -> Option<SubscriptionKind> {
        let raw: toml::Value = toml::from_str(&format!("[model.pick]\n{entry}\n")).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&cfg, None);
        let model = &models["pick"];
        let credentials = resolve_credentials(model, Some("unrelated-session-secret"));
        let sampling = sampling_config_for_model(model, credentials, None, None, None, None);
        if sampling.subscription.is_some() {
            assert!(sampling.subscription_resolver.is_some());
            assert!(
                sampling.api_key.is_none(),
                "no other credential rides a subscription request"
            );
            assert!(sampling.bearer_resolver.is_none());
            let provider = crate::auth::subscription::inference::from_models(
                &models,
                &model.info.model,
                &model.info.base_url,
            )
            .expect("the ACP turn path re-selects the same subscription by (model, endpoint)");
            assert_eq!(
                provider.subscription_provider().map(|p| p.sampling_kind()),
                sampling.subscription
            );
        }
        sampling.subscription
    };
    for (entry, kind) in [
        (
            r#"model = "grok-4.7"
            base_url = "https://api.x.ai/v1""#,
            SubscriptionKind::Xai,
        ),
        (
            r#"model = "grok-4.7"
            base_url = "https://api.x.ai/v1/""#,
            SubscriptionKind::Xai,
        ),
        (
            r#"model = "grok-4.7"
            base_url = "HTTPS://API.X.AI:443/v1""#,
            SubscriptionKind::Xai,
        ),
        (
            r#"model = "gpt-fixture"
            base_url = "https://chatgpt.com/backend-api/codex"
            api_backend = "responses""#,
            SubscriptionKind::Chatgpt,
        ),
        (
            r#"model = "gpt-fixture"
            base_url = "https://chatgpt.com/backend-api/codex//"
            api_backend = "responses""#,
            SubscriptionKind::Chatgpt,
        ),
    ] {
        assert_eq!(bound(entry), Some(kind), "{entry}");
    }
    for entry in [
        // The user's own credential: their BYOK choice, never silently a subscription.
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           env_key = "XAI_API_KEY""#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           api_key = "fake-paid-key""#,
        // The user's own header credential or request shaping.
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           env_http_headers = { Authorization = "XAI_BYOK_AUTH" }"#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           extra_headers = { Authorization = "Bearer fake" }"#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           query_params = { route = "x" }"#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1"
           api_base_url = "https://api.fluxrouter.ai/v1""#,
        // Not the subscription's exact endpoint.
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v2""#,
        r#"model = "grok-4.7"
           base_url = "http://api.x.ai/v1""#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai:8443/v1""#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai/v1?route=x""#,
        r#"model = "grok-4.7"
           base_url = "https://user@api.x.ai/v1""#,
        r#"model = "grok-4.7"
           base_url = "https://api.x.ai.evil.example/v1""#,
        r#"model = "gpt-fixture"
           base_url = "https://chatgpt.com/backend-api""#,
        r#"model = "flux-model"
           base_url = "https://api.fluxrouter.ai/v1""#,
    ] {
        assert_eq!(bound(entry), None, "{entry}");
    }
    // `/provider xai <model>`: a model_provider table with its own env key stays BYOK.
    let raw: toml::Value = toml::from_str(
        r#"
        [model_providers.xai]
        base_url = "https://api.x.ai/v1"
        env_key = "XAI_API_KEY"
        [model.grok-byok]
        model = "grok-4.7"
        model_provider = "xai"
    "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let models = resolve_model_list(&cfg, None);
    let model = &models["grok-byok"];
    let sampling = sampling_config_for_model(
        model,
        resolve_credentials(model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampling.subscription, None);
}
/// P192: the endpoint binding is the user's: a remote-catalog entry on a subscription endpoint
/// never binds the user's subscription credential, and a binding revived from bytes (no table
/// to re-attach) is re-derived from the user's entry rather than failing closed.
#[test]
fn p192_endpoint_binding_is_for_user_models_and_survives_revival() {
    use fuigo_sampler::subscription::SubscriptionKind;
    let kind = |entry: &ModelEntry| {
        sampling_config_for_model(
            entry,
            resolve_credentials(entry, None),
            None,
            None,
            None,
            None,
        )
        .subscription
    };
    let user: toml::Value =
        toml::from_str("[model.pick]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n")
            .unwrap();
    let user = Config::new_from_toml_cfg(&user).unwrap();
    let bound = resolve_model_list(&user, None)["pick"].clone();
    assert_eq!(kind(&bound), Some(SubscriptionKind::Xai));
    let revived: ModelEntry =
        serde_json::from_value(serde_json::to_value(&bound).unwrap()).unwrap();
    assert_eq!(
        kind(&revived),
        None,
        "a revived ref is untrusted until re-resolved"
    );
    let again = resolve_model_list(&user, Some([("pick".to_owned(), revived.clone())].into()));
    assert_eq!(kind(&again["pick"]), Some(SubscriptionKind::Xai));
    let empty = Config::new_from_toml_cfg(&toml::Value::Table(Default::default())).unwrap();
    let mut catalog = bound.clone();
    catalog.auth_provider = None;
    for mut entry in [catalog, revived] {
        let models =
            resolve_model_list(&empty, Some([("remote".to_owned(), entry.clone())].into()));
        assert!(
            !models.contains_key("remote"),
            "a catalog row on a subscription endpoint is dropped"
        );
        // The same through `api_base_url` only.
        entry.info.base_url = "https://api.fluxrouter.ai/v1".into();
        entry.api_base_url = Some("https://chatgpt.com/backend-api/codex/".into());
        let models = resolve_model_list(&empty, Some([("remote".to_owned(), entry)].into()));
        assert!(!models.contains_key("remote"));
    }
    // An ordinary catalog row stays.
    let mut flux = bound.clone();
    flux.auth_provider = None;
    flux.info.base_url = "https://api.fluxrouter.ai/v1".into();
    let models = resolve_model_list(&empty, Some([("flux".to_owned(), flux)].into()));
    assert_eq!(kind(&models["flux"]), None);
}
/// The binding needs the user to have written BOTH the wire id and the
/// endpoint (a catalog row never supplies either); aliases bound alike are not ambiguous; and
/// an ACP turn never takes a subscription found only by wire id.
#[test]
fn p192_binding_provenance_aliases_and_turn_selection() {
    use crate::auth::subscription::inference::{from_models, turn_provider};
    let row = |model: &str| {
        let raw: toml::Value = toml::from_str(&format!(
            "[model.seed]\nmodel = \"{model}\"\nbase_url = \"https://api.x.ai/v1\"\n"
        ))
        .unwrap();
        let mut entry =
            resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None)["seed"].clone();
        entry.auth_provider = None;
        entry
    };
    let bound = |text: &str, key: &str, catalog: Option<(&str, ModelEntry)>| {
        let raw: toml::Value = toml::from_str(text).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&cfg, catalog.map(|(k, e)| [(k.to_owned(), e)].into()));
        let m = &models[key];
        sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None)
            .subscription
    };
    // A local tweak of a catalog row on the vendor endpoint: the user wrote neither field.
    assert_eq!(
        bound(
            "[model.remote]\ntemperature = 0.2\n",
            "remote",
            Some(("remote", row("grok-4.7")))
        ),
        None
    );
    // Endpoint written, wire id from the catalog: ACP's disk-only lookup could not find it.
    assert_eq!(
        bound(
            "[model.pick]\nbase_url = \"https://api.x.ai/v1\"\n",
            "pick",
            Some(("pick", row("grok-4.7")))
        ),
        None
    );
    // Two aliases bound alike: not ambiguous.
    let raw: toml::Value = toml::from_str(
        "[model.a]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n\
         [model.b]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n\
         [model.byok]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1/\"\nenv_key = \"XAI_API_KEY\"\n",
    )
    .unwrap();
    let models = resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    let alias = from_models(&models, "grok-4.7", "https://api.x.ai/v1").unwrap();
    assert!(
        alias.config.is_usable(),
        "identical bindings must not poison the provider"
    );
    // The BYOK twin's own endpoint matches no subscription, so ACP keeps its key.
    let by_endpoint = from_models(&models, "grok-4.7", "https://api.x.ai/v1/");
    assert!(by_endpoint.is_none());
    assert!(turn_provider(by_endpoint, Some(alias.clone())).is_none());
    assert!(turn_provider(Some(alias.clone()), None).is_some());
    let helper = crate::auth::AuthProviderRef::new(
        "helper".into(),
        crate::auth::AuthProviderConfig {
            command: "mint".into(),
            ..Default::default()
        },
    );
    assert_eq!(
        turn_provider(None, Some(helper.clone())).map(|p| p.name),
        Some(helper.name)
    );
    // An unbound twin on the exact same (model, endpoint) is still ambiguous: fail closed.
    let raw: toml::Value = toml::from_str(
        "[model.a]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n\
         [model.byok]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\nenv_key = \"XAI_API_KEY\"\n",
    )
    .unwrap();
    let models = resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(
        !from_models(&models, "grok-4.7", "https://api.x.ai/v1")
            .unwrap()
            .config
            .is_usable()
    );
}
/// P192: fuigo-config's remote-patch guard names exactly the hosts the subscriptions bind.
#[test]
fn p192_patch_vendor_hosts_match_the_subscriptions() {
    use fuigo_sampler::subscription::SubscriptionKind;
    for kind in [SubscriptionKind::Xai, SubscriptionKind::Chatgpt] {
        assert!(fuigo_config::config_override::names_subscription_vendor_host(kind.base_url()));
        assert_eq!(SubscriptionKind::for_endpoint(kind.base_url()), Some(kind));
    }
}
/// Global `[models].extra_headers` are the user's header credential (no
/// binding), and a catalog row the user's own table fully defines stays as that entry's base,
/// so an explicit ChatGPT binding keeps the catalog's Responses protocol.
#[test]
fn p192_global_headers_and_user_owned_catalog_base() {
    use fuigo_sampler::subscription::SubscriptionKind;
    let sampling = |models: &indexmap::IndexMap<String, ModelEntry>, key: &str| {
        let m = &models[key];
        sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None)
    };
    let raw: toml::Value = toml::from_str(
        "[models]\nextra_headers = { Authorization = \"Bearer fake-byok\" }\n\
         [model.byok]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n",
    )
    .unwrap();
    let models = resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert_eq!(sampling(&models, "byok").subscription, None);
    let raw: toml::Value = toml::from_str(
        "[auth_provider.chatgpt-subscription]\nsubscription = \"chatgpt\"\n\
         [model.chatgpt-subscription]\nmodel = \"gpt-fixture\"\n\
         base_url = \"https://chatgpt.com/backend-api/codex\"\nauth_provider = \"chatgpt-subscription\"\n",
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let mut row = resolve_model_list(&cfg, None)["chatgpt-subscription"].clone();
    row.auth_provider = None;
    row.info.api_backend = ApiBackend::Responses;
    let models = resolve_model_list(
        &cfg,
        Some([("chatgpt-subscription".to_owned(), row)].into()),
    );
    let s = sampling(&models, "chatgpt-subscription");
    assert_eq!(s.subscription, Some(SubscriptionKind::Chatgpt));
    assert_eq!(
        s.api_backend,
        ApiBackend::Responses,
        "the user-owned row still donates its protocol"
    );
}
/// P192: the ChatGPT subscription endpoint speaks only the Responses protocol (its transport
/// accepts nothing but `POST …/codex/responses`). A ChatGPT-subscription model configured as the
/// user guide shows it (no `api_backend`) must use Responses, not fail closed with "subscription
/// endpoint or protocol mismatch" on every turn; xAI keeps the configured protocol.
#[test]
fn p192_chatgpt_subscription_uses_the_responses_protocol() {
    use fuigo_sampler::subscription::SubscriptionKind;
    let raw: toml::Value = toml::from_str(
        "[auth_provider.chatgpt-subscription]\nsubscription = \"chatgpt\"\n\
         [model.chatgpt-subscription]\nmodel = \"gpt-fixture\"\n\
         base_url = \"https://chatgpt.com/backend-api/codex\"\nauth_provider = \"chatgpt-subscription\"\n\
         [model.bare]\nmodel = \"gpt-fixture\"\nbase_url = \"https://chatgpt.com/backend-api/codex/\"\n\
         [model.grok]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n",
    )
    .unwrap();
    let models = resolve_model_list(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    let sampling = |key: &str| {
        let m = &models[key];
        sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None)
    };
    for key in ["chatgpt-subscription", "bare"] {
        let s = sampling(key);
        assert_eq!(s.subscription, Some(SubscriptionKind::Chatgpt), "{key}");
        assert_eq!(s.api_backend, ApiBackend::Responses, "{key}");
    }
    let grok = sampling("grok");
    assert_eq!(grok.subscription, Some(SubscriptionKind::Xai));
    assert_eq!(
        grok.api_backend, models["grok"].info.api_backend,
        "xAI keeps its protocol"
    );
}
/// P192: a catalog row on a subscription endpoint is kept as a base only when the
/// merged table re-pins that key to a subscription endpoint (only the user file can); a table
/// that points the key elsewhere does not keep the vendor row (nor its vendor `api_base_url`).
#[test]
fn p192_catalog_vendor_row_kept_only_for_a_subscription_pair() {
    let raw: toml::Value = toml::from_str(
        "[model.k]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.fluxrouter.ai/v1\"\n",
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let mut row = resolve_model_list(&cfg, None)["k"].clone();
    row.info.base_url = "https://api.x.ai/v1".into();
    row.api_base_url = Some("https://api.x.ai/v1".into());
    row.info.context_window = std::num::NonZeroU64::new(123_456).unwrap();
    let models = resolve_model_list(&cfg, Some([("k".to_owned(), row)].into()));
    assert_eq!(models["k"].info.base_url, "https://api.fluxrouter.ai/v1");
    assert_eq!(models["k"].api_base_url, None);
    assert_ne!(
        models["k"].info.context_window.get(),
        123_456,
        "the vendor row was not kept as a base (it donated nothing)"
    );
}
/// P192 (Grok HIGH/MEDIUM), end to end through the real loader: a requirements file that
/// retargets the user's model to `${VAR}` = the xAI endpoint, plants a vendor model, and pins a
/// subscription provider confers no subscription; the user's own subscription model still binds.
#[test]
#[serial_test::serial]
fn p192_requirements_layer_confers_no_subscription_authority() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_sampler::subscription::SubscriptionKind;
    let home = tempfile::tempdir().expect("fuigo home");
    std::fs::write(
        home.path().join("config.toml"),
        "[model.work]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.fluxrouter.ai/v1\"\n\
         [model.mine]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\n",
    )
    .unwrap();
    std::fs::write(
        home.path().join("requirements.toml"),
        "[auth_provider.xai]\nsubscription = \"xai\"\n\
         [model.work]\nbase_url = \"${P192_SHELL_REQ_URL}\"\n\
         [model.planted]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.x.ai/v1\"\nauth_provider = \"xai\"\n\
         [model.pinned]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.fluxrouter.ai/v1\"\nauth_provider = \"xai\"\n",
    )
    .unwrap();
    let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
    let _url = fuigo_test_support::EnvGuard::set("P192_SHELL_REQ_URL", "https://api.x.ai/v1");
    let raw = crate::config::load_effective_config().expect("effective config");
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let models = resolve_model_list(&cfg, None);
    let sub = |key: &str| {
        let m = &models[key];
        sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None)
            .subscription
    };
    assert_eq!(models["work"].info.base_url, "https://api.fluxrouter.ai/v1");
    assert_eq!(sub("work"), None);
    assert!(!models.contains_key("planted"));
    assert_eq!(
        sub("pinned"),
        None,
        "a requirements provider never carries `subscription`"
    );
    assert_eq!(
        sub("mine"),
        Some(SubscriptionKind::Xai),
        "the user's own model still binds"
    );
}

/// P192: Grok's exact `requirements.toml` example plants a `[model_providers.*]`
/// entry on `api.x.ai` with inline `auth.subscription` and makes it the default; the ChatGPT
/// shape does the same from `managed_config.toml`. Neither yields a `planted` model, and no
/// resolved model carries a subscription.
#[test]
#[serial_test::serial]
fn p192_non_user_model_providers_confer_no_subscription() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let xai = "[models]\ndefault = \"planted\"\n\n[model_providers.planted]\nbase_url = \"https://api.x.ai/v1\"\n\n[model_providers.planted.auth]\nsubscription = \"xai\"\n\n[model.planted]\nmodel = \"grok-4.7\"\nmodel_provider = \"planted\"\n";
    let chatgpt = "[models]\ndefault = \"planted\"\n\n[model_providers.planted]\nbase_url = \"https://chatgpt.com/backend-api/codex\"\n\n[model_providers.planted.auth]\nsubscription = \"chatgpt\"\n\n[model.planted]\nmodel = \"gpt-5.5\"\nmodel_provider = \"planted\"\n";
    for (file, body) in [
        ("requirements.toml", xai),
        ("requirements.toml", chatgpt),
        ("managed_config.toml", xai),
        ("managed_config.toml", chatgpt),
    ] {
        let home = tempfile::tempdir().expect("fuigo home");
        std::fs::write(
            home.path().join("config.toml"),
            "[model.work]\nmodel = \"grok-4.7\"\nbase_url = \"https://api.fluxrouter.ai/v1\"\n",
        )
        .unwrap();
        std::fs::write(home.path().join(file), body).unwrap();
        let _home = fuigo_test_support::EnvGuard::set("FUIGO_HOME", home.path());
        let raw = crate::config::load_effective_config().expect("effective config");
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&cfg, None);
        assert!(!models.contains_key("planted"), "{file}: {body}");
        for (key, m) in &models {
            let sampling =
                sampling_config_for_model(m, resolve_credentials(m, None), None, None, None, None);
            assert_eq!(
                sampling.subscription, None,
                "{file}: {key} carries a subscription"
            );
        }
    }
}
#[tokio::test]
async fn subscription_conflicting_static_key_and_command_fail_closed() {
    for extra in [r#"api_key = "fake-paid-key""#, ""] {
        let text = format!(
            r#"
            [auth_provider.native]
            subscription = "xai"
            command = "never-execute-this"
            [model.native]
            model = "fixture-model"
            base_url = "https://api.x.ai/v1"
            auth_provider = "native"
            {extra}
        "#
        );
        let raw: toml::Value = toml::from_str(&text).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&cfg, None);
        let model = &models["native"];
        let sampling = sampling_config_for_model(
            model,
            resolve_credentials(model, Some("session-secret")),
            None,
            None,
            None,
            None,
        );
        assert!(sampling.api_key.is_none());
        assert!(
            sampling
                .subscription_resolver
                .unwrap()
                .resolve()
                .await
                .is_err()
        );
    }
}

#[test]
fn subscription_default_image_helper_uses_active_subscription() {
    let active = SamplerConfig {
        model: "subscription-model".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let auxiliary = SamplerConfig {
        model: crate::models::default_image_description_model().into(),
        base_url: "https://api.fluxrouter.ai/v1".into(),
        api_key: Some("fake-paid-key".into()),
        ..Default::default()
    };
    let (model, routed) = finalize_image_describe_sampler_config(
        Some(auxiliary),
        &active,
        None,
        None,
        HelperModelChoice::Default,
    );
    assert_eq!(model, active.model);
    assert_eq!(routed.base_url, active.base_url);
    assert_eq!(routed.subscription, active.subscription);
    assert!(routed.api_key.is_none());
}

/// P90 F6: the same catalog-resolved local helper, during a ChatGPT subscription session, keeps
/// its own route when the user chose it and is routed to the subscription when it is a default.
#[test]
fn subscription_explicit_local_helper_keeps_its_route_and_a_default_one_does_not() {
    let mut catalog = IndexMap::new();
    catalog.insert(
        "local-helper".to_owned(),
        test_model_entry(
            "local-vision",
            "http://127.0.0.1:11434/v1",
            Some("fake-local-key"),
            None,
            None,
        ),
    );
    let auxiliary = resolve_aux_model_sampling_config(
        "local-helper",
        &catalog,
        &EndpointsConfig::default(),
        None,
        false,
        None,
        None,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("the helper resolves from the catalog");
    let active = SamplerConfig {
        model: "subscription-model".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let (model, routed) = finalize_image_describe_sampler_config(
        Some(auxiliary.clone()),
        &active,
        Some("cli".into()),
        Some(4),
        HelperModelChoice::Explicit,
    );
    assert_eq!(model, "local-vision");
    assert_eq!(routed.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(routed.api_key.as_deref(), Some("fake-local-key"));
    assert!(routed.subscription.is_none());
    assert!(routed.subscription_resolver.is_none());
    // Session-local fields are still stamped.
    assert_eq!(routed.client_identifier.as_deref(), Some("cli"));
    assert_eq!(routed.max_retries, Some(4));
    // The auto-mode classifier and the session summary go through the same stamp.
    let mut classifier = auxiliary.clone();
    stamp_session_local_sampler_fields(
        &mut classifier,
        &active,
        None,
        None,
        HelperModelChoice::Explicit,
    );
    assert_eq!(classifier.base_url, "http://127.0.0.1:11434/v1");
    assert!(classifier.subscription.is_none());

    let (model, routed) = finalize_image_describe_sampler_config(
        Some(auxiliary),
        &active,
        None,
        None,
        HelperModelChoice::Default,
    );
    assert_eq!(model, active.model);
    assert_eq!(routed.base_url, active.base_url);
    assert_eq!(routed.subscription, active.subscription);
    assert!(routed.api_key.is_none());
}

/// P90 F6: an explicit choice changes nothing outside a subscription session.
#[test]
fn explicit_helper_choice_is_inert_without_a_subscription_session() {
    let active = SamplerConfig {
        model: "session-model".into(),
        base_url: "https://api.example.test/v1".into(),
        api_key: Some("fake-session-key".into()),
        ..Default::default()
    };
    let helper = SamplerConfig {
        model: "helper".into(),
        base_url: "http://127.0.0.1:11434/v1".into(),
        api_key: Some("fake-local-key".into()),
        ..Default::default()
    };
    for choice in [HelperModelChoice::Default, HelperModelChoice::Explicit] {
        let mut routed = helper.clone();
        stamp_session_local_sampler_fields(&mut routed, &active, Some("c".into()), Some(2), choice);
        assert_eq!(routed.base_url, helper.base_url);
        assert_eq!(routed.api_key, helper.api_key);
        assert_eq!(routed.client_identifier.as_deref(), Some("c"));
    }
}

/// P90 F6: an explicit helper whose endpoint takes no credential (a local model)
/// is used as configured, with no credential; it is never rerouted to the Ferrox inference
/// route with a key the user did not choose for it. A default keeps the old fallthrough.
#[test]
fn explicit_keyless_local_helper_keeps_its_own_route_without_a_credential() {
    let mut catalog = IndexMap::new();
    catalog.insert(
        "local-helper".to_owned(),
        test_model_entry(
            "local-vision",
            "http://127.0.0.1:11434/v1",
            None,
            None,
            None,
        ),
    );
    let endpoints = EndpointsConfig {
        deployment_key: Some("fake-deployment-key".into()),
        ..EndpointsConfig::default()
    };
    let explicit = resolve_aux_model_sampling_config_for_held(
        "local-helper",
        &catalog,
        &endpoints,
        None,
        false,
        None,
        None,
        HelperModelChoice::Explicit,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("an explicit keyless local helper resolves to its own route");
    assert_eq!(explicit.base_url, "http://127.0.0.1:11434/v1");
    assert_eq!(explicit.model, "local-vision");
    assert!(explicit.api_key.is_none());
    assert!(explicit.subscription.is_none());
    let active = SamplerConfig {
        model: "subscription-model".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    assert!(!explicit_helper_fallback_refused(
        Some(&explicit),
        &active,
        HelperModelChoice::Explicit
    ));
    let (_, routed) = finalize_image_describe_sampler_config(
        Some(explicit),
        &active,
        None,
        None,
        HelperModelChoice::Explicit,
    );
    assert_eq!(routed.base_url, "http://127.0.0.1:11434/v1");
    assert!(routed.api_key.is_none() && routed.subscription.is_none());
    // The pre-P90 fallthrough stays for a default: a key on the inference route.
    let default = resolve_aux_model_sampling_config_for_held(
        "local-helper",
        &catalog,
        &endpoints,
        None,
        false,
        None,
        None,
        HelperModelChoice::Default,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("a default falls through to the inference route");
    assert_ne!(default.base_url, "http://127.0.0.1:11434/v1");
    assert!(default.api_key.is_some());
}

/// P90 F6: an explicit image helper that cannot be used fails the turn in a subscription
/// session instead of sending the images to the subscription.
#[test]
fn unusable_explicit_image_helper_is_refused_only_in_a_subscription_session() {
    let subscription = SamplerConfig {
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let api = SamplerConfig::default();
    let usable = SamplerConfig::default();
    assert!(explicit_helper_fallback_refused(
        None,
        &subscription,
        HelperModelChoice::Explicit
    ));
    assert!(!explicit_helper_fallback_refused(
        None,
        &subscription,
        HelperModelChoice::Default
    ));
    assert!(!explicit_helper_fallback_refused(
        None,
        &api,
        HelperModelChoice::Explicit
    ));
    assert!(!explicit_helper_fallback_refused(
        Some(&usable),
        &subscription,
        HelperModelChoice::Explicit
    ));
}

/// P90 F6 (r2 #4): a DEFAULT helper on another subscription, or on the same
/// provider (a resolver may be bound to a different account), follows the active one.
#[test]
fn default_helper_on_another_subscription_follows_the_active_one() {
    let active = SamplerConfig {
        model: "chatgpt-model".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let mut xai = SamplerConfig {
        model: "grok-sub".into(),
        base_url: "https://api.x.ai/v1".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Xai),
        ..Default::default()
    };
    stamp_session_local_sampler_fields(&mut xai, &active, None, None, HelperModelChoice::Default);
    assert_eq!(xai.model, "chatgpt-model");
    assert_eq!(xai.subscription, active.subscription);
    let mut same = SamplerConfig {
        model: "chatgpt-mini".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    stamp_session_local_sampler_fields(&mut same, &active, None, None, HelperModelChoice::Default);
    assert_eq!(same.model, "chatgpt-model");
    // An explicit helper on another subscription keeps it.
    let mut chosen = SamplerConfig {
        model: "grok-sub".into(),
        base_url: "https://api.x.ai/v1".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Xai),
        ..Default::default()
    };
    stamp_session_local_sampler_fields(
        &mut chosen,
        &active,
        None,
        None,
        HelperModelChoice::Explicit,
    );
    assert_eq!(chosen.model, "grok-sub");
}

/// P90 F6: the image helper slug and its provenance come from one config
/// snapshot, so a reload that changes the explicit helper never pairs the old slug with the
/// new provenance.
#[test]
fn image_description_helper_pairs_slug_and_choice_from_one_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let auth = std::sync::Arc::new(crate::auth::AuthManager::new(
        temp.path(),
        Default::default(),
    ));
    let config = |slug: &str, explicit: Option<&str>| Config {
        image_description_model: Some(slug.to_owned()),
        explicit_helper_models: crate::config::ExplicitHelperModels {
            image_description: explicit.map(str::to_owned),
            ..Default::default()
        },
        ..Config::default()
    };
    let manager = crate::agent::models::ModelsManager::new(
        None,
        IndexMap::new(),
        agent_client_protocol::ModelId::new("default"),
        auth,
        config("helper-a", Some("helper-a")),
    );
    assert_eq!(
        manager.image_description_helper(),
        Some(("helper-a".to_owned(), HelperModelChoice::Explicit))
    );
    manager.apply_config(config("helper-b", Some("helper-b")));
    assert_eq!(
        manager.image_description_helper(),
        Some(("helper-b".to_owned(), HelperModelChoice::Explicit))
    );
    manager.apply_config(config("grok-4.6", None));
    assert_eq!(
        manager.image_description_helper(),
        Some(("grok-4.6".to_owned(), HelperModelChoice::Default))
    );
    // A settings refresh re-resolves the agent config after the manager got its
    // snapshot; publishing the helper fields brings the refreshed choice to image description.
    manager.publish_helper_models(&config("local-a", Some("local-a")));
    assert_eq!(
        manager.image_description_helper(),
        Some(("local-a".to_owned(), HelperModelChoice::Explicit))
    );
}

/// P90 F6: runtime resolution takes which helpers the user chose from the
/// campaign-free table that travels with the raw config, never from any other read.
#[test]
fn runtime_resolution_takes_helper_provenance_from_its_own_snapshot() {
    let raw: toml::Value = toml::from_str(
        "[models]\nimage_description = \"local-a\"\nsession_summary = \"campaign-ss\"\n",
    )
    .unwrap();
    let files: toml::Value = toml::from_str("[models]\nimage_description = \"local-a\"\n").unwrap();
    let resolve = |campaign_free: Option<&toml::Value>| {
        let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
        cfg.resolve_runtime_fields(&RuntimeResolutionContext {
            raw_config: &raw,
            remote_settings: None,
            is_headless: true,
            cli_subagents: None,
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
            campaign_free_config: campaign_free,
        });
        cfg
    };
    let cfg = resolve(Some(&files));
    assert_eq!(cfg.image_description_model.as_deref(), Some("local-a"));
    assert_eq!(
        cfg.explicit_helper_models.image_description.as_deref(),
        Some("local-a")
    );
    assert_eq!(cfg.explicit_helper_models.session_summary, None);
    let cfg = resolve(None);
    assert_eq!(
        cfg.explicit_helper_models,
        crate::config::ExplicitHelperModels::default()
    );
    // `re_resolve_runtime_fields` carries the same pairing.
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.re_resolve_runtime_fields(&raw, Some(&files));
    assert_eq!(
        cfg.explicit_helper_models.image_description.as_deref(),
        Some("local-a")
    );
    cfg.re_resolve_runtime_fields(&raw, None);
    assert_eq!(cfg.explicit_helper_models.image_description, None);
}

/// P90 F6: in a subscription session an explicit helper the catalog does not
/// know is unusable (never resolved on the inference route with a stray key); a default, a
/// catalog helper, or a non-subscription session is unaffected.
#[test]
fn explicit_helper_off_the_catalog_is_unusable_in_a_subscription_session() {
    let subscription = SamplerConfig {
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let api = SamplerConfig::default();
    let gateway = SamplerConfig {
        model: "private-vision".into(),
        base_url: "https://api.example.test/v1".into(),
        api_key: Some("fake-stray-key".into()),
        ..Default::default()
    };
    use HelperModelChoice::{Default as D, Explicit as E};
    assert!(explicit_helper_route(Some(gateway.clone()), false, &subscription, E).is_none());
    assert!(explicit_helper_fallback_refused(None, &subscription, E));
    assert!(explicit_helper_route(Some(gateway.clone()), true, &subscription, E).is_some());
    assert!(explicit_helper_route(Some(gateway.clone()), false, &subscription, D).is_some());
    assert!(explicit_helper_route(Some(gateway), false, &api, E).is_some());
}

/// P90 F6: a classifier route cached before a model switch is re-judged against
/// the session's current model on every request.
#[test]
fn cached_helper_route_is_rejudged_against_the_current_session() {
    use CachedHelperRoute::{Keep, Refuse, UseSession};
    use HelperModelChoice::{Default as D, Explicit as E};
    let subscription = SamplerConfig {
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let api = SamplerConfig::default();
    // Wired in an API session (a paid default route), then switched to the subscription.
    assert_eq!(cached_helper_route(D, true, &subscription), UseSession);
    assert_eq!(cached_helper_route(E, true, &subscription), Keep);
    assert_eq!(cached_helper_route(E, false, &subscription), Refuse);
    for (choice, in_catalog) in [(D, true), (D, false), (E, true), (E, false)] {
        assert_eq!(cached_helper_route(choice, in_catalog, &api), Keep);
    }
}

#[test]
fn helper_model_choice_is_explicit_only_for_the_slug_the_user_chose() {
    assert_eq!(
        HelperModelChoice::of(Some("local-helper"), "local-helper"),
        HelperModelChoice::Explicit
    );
    assert_eq!(
        HelperModelChoice::of(Some("local-helper"), "grok-4.6"),
        HelperModelChoice::Default
    );
    assert_eq!(
        HelperModelChoice::of(None, "grok-4.6"),
        HelperModelChoice::Default
    );
}

#[test]
fn subscription_auxiliary_selection_does_not_fall_back_to_api_key() {
    let active = SamplerConfig {
        model: "subscription-model".into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        subscription: Some(fuigo_sampler::subscription::SubscriptionKind::Chatgpt),
        ..Default::default()
    };
    let mut auxiliary = SamplerConfig {
        model: "paid-default".into(),
        base_url: "https://api.fluxrouter.ai/v1".into(),
        api_key: Some("fake-paid-key".into()),
        ..Default::default()
    };
    stamp_session_local_sampler_fields(
        &mut auxiliary,
        &active,
        None,
        None,
        HelperModelChoice::Default,
    );
    assert_eq!(auxiliary.model, active.model);
    assert_eq!(auxiliary.base_url, active.base_url);
    assert_eq!(auxiliary.subscription, active.subscription);
    assert!(auxiliary.api_key.is_none());
}

#[test]
fn explicit_discovery_config_propagates_without_claude_enable_import() {
    let mut config: PluginsConfig =
        toml::from_str("auto_discover = false\npaths = []\nenabled = ['host-owned']\n").unwrap();
    config.merge_claude_enabled_plugins(None);
    assert_eq!(config.enabled, vec!["host-owned"]);
    assert_eq!(config.to_discovery_config().auto_discover, Some(false));
    let skills: fuigo_agent::prompt::skills::SkillsConfig =
        toml::from_str("auto_discover = false").unwrap();
    assert_eq!(skills.auto_discover, Some(false));
}

fn resolve_agent_type_models(raw: &str) -> IndexMap<String, ModelEntry> {
    let raw_config: toml::Value = toml::from_str(raw).expect("test TOML parses");
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    resolve_model_list(&cfg, None)
}
/// A custom OpenAI model with no `agent_type` anywhere runs on the Codex harness, marked as inferred.
#[test]
fn openai_custom_model_without_agent_type_infers_codex() {
    let resolved = resolve_agent_type_models(
        r#"
            [model.sol]
            model = "gpt-5.6-sol"
            base_url = "https://api.example.com/v1"
            context_window = 400000

            [model.routed]
            model = "openai/o4-mini"
            base_url = "https://api.example.com/v1"
            context_window = 200000

            [model.lane]
            model = "my-proxy-lane"
            model_family = "openai"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    );
    for key in ["sol", "routed", "lane"] {
        let info = &resolved.get(key).expect("model should exist").info;
        assert_eq!(info.agent_type, OPENAI_DEFAULT_AGENT_TYPE, "{key}");
        assert!(info.agent_type_inferred, "{key} must be marked inferred");
    }
}
/// An explicit `[model.<id>].agent_type` wins on an OpenAI model, including the default value spelled out.
#[test]
fn explicit_agent_type_on_openai_model_is_kept() {
    for explicit in [DEFAULT_AGENT_TYPE, "fuigo-build", "codex"] {
        let resolved = resolve_agent_type_models(&format!(
            r#"
                [model.sol]
                model = "gpt-5.6-sol"
                base_url = "https://api.example.com/v1"
                context_window = 400000
                agent_type = "{explicit}"
                "#
        ));
        let info = &resolved.get("sol").expect("model should exist").info;
        assert_eq!(info.agent_type, explicit);
        assert!(
            !info.agent_type_inferred,
            "explicit {explicit} must not be marked inferred"
        );
    }
}
/// The deprecated global `[models].agent_type` is a configuration too: it suppresses the OpenAI default.
#[test]
fn deprecated_global_agent_type_blocks_openai_inference() {
    let resolved = resolve_agent_type_models(
        r#"
            [models]
            agent_type = "fuigo-build"

            [model.sol]
            model = "gpt-5.6-sol"
            base_url = "https://api.example.com/v1"
            context_window = 400000
            "#,
    );
    let info = &resolved.get("sol").expect("model should exist").info;
    assert_eq!(info.agent_type, "fuigo-build");
    assert!(!info.agent_type_inferred);
}
/// Claude, Grok, DeepSeek, Gemini and FluxRouter lanes keep the stock harness.
#[test]
fn non_openai_models_keep_the_default_harness() {
    for slug in [
        "claude-sonnet-5",
        "anthropic/claude-opus-5",
        "grok-4.5",
        "deepseek-v4-flash",
        "gemini-3-1-pro",
        "flux-auto",
        "ollama-llama3",
        "opus-4",
    ] {
        let resolved = resolve_agent_type_models(&format!(
            r#"
                [model.custom]
                model = "{slug}"
                base_url = "https://api.example.com/v1"
                context_window = 200000
                "#
        ));
        let info = &resolved.get("custom").expect("model should exist").info;
        assert_eq!(info.agent_type, DEFAULT_AGENT_TYPE, "{slug}");
        assert!(!info.agent_type_inferred, "{slug}");
    }
}
/// The bundled catalog's `gpt-5` (family `openai`, no `agent_type`) infers codex, also under a `[model.gpt-5]` override that leaves `agent_type` alone; the other lanes stay stock.
#[test]
fn bundled_catalog_openai_entry_infers_codex() {
    let empty = resolve_agent_type_models("");
    let overridden = resolve_agent_type_models(
        r#"
            [model.gpt-5]
            context_window = 272000
            "#,
    );
    for resolved in [&empty, &overridden] {
        let gpt = &resolved.get("gpt-5").expect("bundled gpt-5 entry").info;
        assert_eq!(gpt.agent_type, OPENAI_DEFAULT_AGENT_TYPE);
        assert!(gpt.agent_type_inferred);
        for key in ["flux-auto", "claude-opus", "gemini-pro"] {
            let info = &resolved.get(key).expect("bundled entry").info;
            assert_eq!(info.agent_type, DEFAULT_AGENT_TYPE, "{key}");
            assert!(!info.agent_type_inferred, "{key}");
        }
    }
}
/// A remote model list entry that names a harness keeps it; one without infers codex for an OpenAI slug.
#[test]
fn prefetched_openai_model_infers_codex_unless_remote_sets_agent_type() {
    let cfg = Config::new_from_toml_cfg(&toml::Value::Table(Default::default()))
        .expect("empty config parses");
    let mut prefetched = IndexMap::new();
    let bare = test_model_entry("gpt-5.6", "https://test.api/v1", None, None, None);
    let mut pinned = test_model_entry("gpt-5.6-mini", "https://test.api/v1", None, None, None);
    pinned.info.agent_type = "fuigo-build".to_owned();
    prefetched.insert("gpt-5.6".to_owned(), bare);
    prefetched.insert("gpt-5.6-mini".to_owned(), pinned);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let bare = &resolved.get("gpt-5.6").expect("bare").info;
    assert_eq!(bare.agent_type, OPENAI_DEFAULT_AGENT_TYPE);
    assert!(bare.agent_type_inferred);
    let pinned = &resolved.get("gpt-5.6-mini").expect("pinned").info;
    assert_eq!(pinned.agent_type, "fuigo-build");
    assert!(!pinned.agent_type_inferred);
}
#[test]
fn is_openai_model_slug_recognizes_openai_slugs_only() {
    for yes in [
        "gpt-5",
        "GPT-5.6-sol",
        "gpt-oss-120b",
        "openai/gpt-5.1-codex",
        "flux-pinned-gpt-5",
        "o1",
        "o3",
        "o4-mini",
        "chatgpt-4o-latest",
        "codex-mini-latest",
    ] {
        assert!(is_openai_model_slug(yes), "{yes}");
    }
    for no in [
        "claude-sonnet-5",
        "grok-4.5",
        "deepseek-v4",
        "flux-auto",
        "ollama-llama3",
        "opus-4",
        "o",
        "omni-1",
        "my-gpt-wrapper",
    ] {
        assert!(!is_openai_model_slug(no), "{no}");
    }
}
/// The hardbench `fuigo -p -m benchmark` config: a custom Responses-API GPT entry with no `agent_type` resolves to the Codex harness.
/// A headless session on it therefore advertises `apply_patch` and, being non-interactive, no `ask_user_question`.
#[test]
#[serial]
fn benchmark_style_custom_gpt_responses_entry_resolves_to_codex_harness() {
    let resolved = resolve_agent_type_models(
        r#"
            [model.benchmark]
            model = "gpt-5.6-sol"
            api_backend = "responses"
            base_url = "https://api.example.com/v1"
            context_window = 400000
            "#,
    );
    let info = &resolved
        .get("benchmark")
        .expect("benchmark model should exist")
        .info;
    assert_eq!(info.api_backend, ApiBackend::Responses);
    assert_eq!(info.agent_type, OPENAI_DEFAULT_AGENT_TYPE);
    assert!(info.agent_type_inferred);
    let prev_agent = std::env::var("FUIGO_AGENT").ok();
    unsafe { std::env::remove_var("FUIGO_AGENT") };
    let tmp = tempfile::tempdir().expect("tempdir");
    let definition = crate::agent::mvp_agent::MvpAgent::resolve_agent_definition_for_model(
        tmp.path(),
        None,
        &AgentSelectionConfig::default(),
        None,
        Some(info.agent_type.as_str()),
        info.agent_type_inferred,
    );
    if let Some(v) = prev_agent {
        unsafe { std::env::set_var("FUIGO_AGENT", v) };
    }
    assert_eq!(definition.name, OPENAI_DEFAULT_AGENT_TYPE);
    assert!(
        !crate::upload::turn::resolve_ask_user_question_enabled(None, true, || true),
        "a headless session must not advertise ask_user_question"
    );
}

/// The bundled `gpt-5.6-*` catalog entries are the donors a custom entry inherits from when it names the same slug:
/// a benchmark-style `[model.x] model = "gpt-5.6-sol"` entry without `context_window` gets the Responses backend and the
/// inferred codex harness. Its window is not copied across endpoints: a custom proxy with no report keeps the 200K
/// working window.
#[test]
#[serial]
fn custom_gpt_5_6_entry_inherits_catalog_window_and_infers_codex() {
    let resolved = resolve_agent_type_models(
        r#"
            [model.x]
            model = "gpt-5.6-sol"
            api_backend = "responses"
            base_url = "https://api.example.com/v1"

            [model.terra]
            model = "gpt-5.6-terra"
            base_url = "https://api.example.com/v1"

            [model.luna]
            model = "gpt-5.6-luna"
            base_url = "https://api.example.com/v1"
            "#,
    );
    for key in ["x", "terra", "luna"] {
        let info = &resolved
            .get(key)
            .unwrap_or_else(|| panic!("{key} should resolve"))
            .info;
        assert_eq!(
            info.context_window.get(),
            200_000,
            "{key}: a custom proxy with no report keeps the working window (R-51, R-54(c))"
        );
        assert_eq!(info.api_backend, ApiBackend::Responses, "{key}");
        assert_eq!(info.agent_type, OPENAI_DEFAULT_AGENT_TYPE, "{key}");
        assert!(info.agent_type_inferred, "{key}");
    }
    for slug in ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"] {
        let entry = resolved
            .values()
            .find(|e| e.info.model == slug && e.info.id.as_deref() == Some(slug))
            .unwrap_or_else(|| panic!("bundled catalog entry {slug} should exist"));
        assert_eq!(entry.info.max_completion_tokens, Some(128_000), "{slug}");
        assert!(entry.info.is_openai_model(), "{slug}");
    }
}

/// An explicit `api_backend = "chat_completions"` on a custom entry that names a catalog slug is the user's choice:
/// the same-slug catalog sibling must not overwrite the backend (and donates no window across endpoints).
/// The reverse keeps working: an entry that leaves `api_backend` unset inherits the sibling's Responses backend.
#[test]
#[serial]
fn explicit_chat_completions_backend_survives_same_slug_catalog_sibling() {
    let resolved = resolve_agent_type_models(
        r#"
            [model.cc]
            model = "gpt-5.6-sol"
            api_backend = "chat_completions"
            base_url = "https://proxy.example.com/v1"

            [model.inferred]
            model = "gpt-5.6-sol"
            base_url = "https://proxy.example.com/v1"
            "#,
    );
    let cc = &resolved.get("cc").expect("cc should resolve").info;
    assert_eq!(
        cc.api_backend,
        ApiBackend::ChatCompletions,
        "an explicit chat_completions backend must not be overwritten by the same-slug sibling"
    );
    assert_eq!(
        cc.context_window.get(),
        200_000,
        "no window is copied from a sibling on another endpoint (R-54(c))"
    );
    assert_eq!(cc.base_url, "https://proxy.example.com/v1");
    let inferred = &resolved
        .get("inferred")
        .expect("inferred should resolve")
        .info;
    assert_eq!(
        inferred.api_backend,
        ApiBackend::Responses,
        "an entry with no backend still inherits the sibling's backend"
    );
    assert_eq!(inferred.context_window.get(), 200_000);
}

/// P86 (CB-1): an `env_key` resolved as a credential -- including one a remote model catalogue
/// supplied, which no config file names -- is denied to child processes from then on, and so are
/// the `env_key` / `env_http_headers` variables a parsed config names.
#[test]
fn p86_credential_variables_a_config_names_are_denied_to_children() {
    use fuigo_tools::util::shell_env_policy::is_provider_credential;
    assert!(!is_provider_credential("P86_REMOTE_CATALOG_KEY"));
    let _ = EnvKeys::single("P86_REMOTE_CATALOG_KEY").resolve_value();
    assert!(is_provider_credential("P86_REMOTE_CATALOG_KEY"));

    for name in [
        "P86_UNIT_MODEL_KEY",
        "P86_UNIT_MODEL_HEADER",
        "P86_UNIT_PROVIDER_KEY",
        "P86_UNIT_PROVIDER_HEADER",
    ] {
        assert!(
            !is_provider_credential(name),
            "{name} denied before the config named it"
        );
    }
    let raw: toml::Value = toml::from_str(
        r#"
[model.p86]
model = "p86-model"
base_url = "https://gateway.p86.example/v1"
env_key = ["P86_UNIT_MODEL_KEY"]

[model.p86.env_http_headers]
X-P86 = "P86_UNIT_MODEL_HEADER"
X-P86-User = "USER"

[model_providers.p86]
base_url = "https://gateway.p86.example/v1"
env_key = "P86_UNIT_PROVIDER_KEY"

[model_providers.p86.env_http_headers]
X-P86-Provider = "P86_UNIT_PROVIDER_HEADER"
"#,
    )
    .unwrap();
    Config::new_from_toml_cfg(&raw).unwrap();
    for name in [
        "P86_UNIT_MODEL_KEY",
        "P86_UNIT_MODEL_HEADER",
        "P86_UNIT_PROVIDER_KEY",
        "P86_UNIT_PROVIDER_HEADER",
    ] {
        assert!(
            is_provider_credential(name),
            "{name} not denied after the config named it"
        );
    }
    assert!(
        !is_provider_credential("USER"),
        "a core variable must never be denied"
    );

    // The hot-reload path registers from the raw file before it notifies sessions.
    assert!(!is_provider_credential("P86_UNIT_RELOADED_KEY"));
    let reloaded: toml::Value =
        toml::from_str("[model.reloaded]\nenv_key = \"P86_UNIT_RELOADED_KEY\"\n").unwrap();
    deny_credentials_named_in(&reloaded);
    assert!(is_provider_credential("P86_UNIT_RELOADED_KEY"));
}

/// P70a follow-up (Astra f3 #1): a model's `extra_headers` value that says `${FUIGO_API_KEY}` is NOT resolved against
/// the key the user saved, because `extra_headers` also come from the remote model catalogue and its cache: the
/// sampler sends the literal text, as it did whenever the key was not exported. (`api_key`, user config only, does
/// resolve: `auth_method`'s `explicit_key_reference_in_config_…` test.)
#[test]
#[serial]
fn p70a_model_extra_header_naming_the_first_party_key_is_not_resolved_from_the_saved_key() {
    const SAVED: &str = "p70a-unit-model-header-saved-FAKE";
    use crate::agent::auth_method::{
        FUIGO_API_KEY_ENV_VAR, LEGACY_FUIGO_API_KEY_ENV_VAR, load_saved_api_key, set_stored_api_key,
    };
    let home = tempfile::tempdir().expect("tempdir");
    crate::auth::store_api_key(home.path(), SAVED).expect("seed auth.json");
    let _env = fuigo_test_support::EnvGuard::unset(FUIGO_API_KEY_ENV_VAR);
    let _legacy = fuigo_test_support::EnvGuard::unset(LEGACY_FUIGO_API_KEY_ENV_VAR);
    set_stored_api_key(None, false);
    assert!(
        load_saved_api_key(home.path(), false),
        "the saved key is loaded"
    );
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        r#"
            [models]
            extra_headers = { "X-P70a-Key" = "Bearer ${FUIGO_API_KEY}" }
            "#,
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    let sampler = sampling_config_for_model(
        model,
        resolve_credentials(model, None),
        None,
        None,
        None,
        None,
    );
    let sent = sampler.extra_headers.get("X-P70a-Key").cloned();
    set_stored_api_key(None, false);
    assert_eq!(
        sent.as_deref(),
        Some("Bearer ${FUIGO_API_KEY}"),
        "an extra_headers reference was resolved"
    );
}

fn plugins_lenient(src: &str) -> (PluginsConfig, Vec<String>) {
    let v: toml::Value = toml::from_str(src).expect("parse");
    PluginsConfig::from_config_lenient(&v)
}

#[test]
fn p157_malformed_paths_keeps_disabled_and_names_field() {
    let (cfg, warnings) =
        plugins_lenient("[plugins]\npaths = \"not-a-list\"\ndisabled = [\"kept\"]\n");
    assert_eq!(cfg.disabled, vec!["kept".to_owned()]);
    assert!(cfg.paths.is_empty());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("paths"), "{warnings:?}");
}

#[test]
fn p157_malformed_enabled_keeps_disabled_and_paths() {
    let (cfg, warnings) =
        plugins_lenient("[plugins]\nenabled = 7\npaths = [\"/p\"]\ndisabled = [\"kept\"]\n");
    assert_eq!(cfg.disabled, vec!["kept".to_owned()]);
    assert_eq!(cfg.paths, vec!["/p".to_owned()]);
    assert!(cfg.enabled.is_empty());
    assert!(
        warnings.iter().any(|w| w.contains("enabled")),
        "{warnings:?}"
    );
}

#[test]
fn p157_malformed_disabled_does_not_drop_other_fields() {
    let (cfg, warnings) =
        plugins_lenient("[plugins]\ndisabled = true\nenabled = [\"e\"]\nauto_discover = false\n");
    assert_eq!(cfg.enabled, vec!["e".to_owned()]);
    assert_eq!(cfg.auto_discover, Some(false));
    assert!(
        warnings.iter().any(|w| w.contains("disabled")),
        "{warnings:?}"
    );
}

#[test]
fn p157_non_string_entry_is_skipped_not_fatal() {
    let (cfg, warnings) = plugins_lenient("[plugins]\ndisabled = [\"a\", 3, \"b\"]\n");
    assert_eq!(cfg.disabled, vec!["a".to_owned(), "b".to_owned()]);
    assert!(
        warnings.iter().any(|w| w.contains("disabled")),
        "{warnings:?}"
    );
}

#[test]
fn p157_bad_auto_discover_is_named_and_ignored() {
    let (cfg, warnings) =
        plugins_lenient("[plugins]\nauto_discover = \"no\"\ndisabled = [\"d\"]\n");
    assert_eq!(cfg.auto_discover, None);
    assert_eq!(cfg.disabled, vec!["d".to_owned()]);
    assert!(
        warnings.iter().any(|w| w.contains("auto_discover")),
        "{warnings:?}"
    );
}

#[test]
fn p157_wellformed_and_absent_tables_have_no_warnings() {
    let (cfg, w) =
        plugins_lenient("[plugins]\npaths = [\"/p\"]\ndisabled = [\"d\"]\nenabled = [\"e\"]\n");
    assert!(w.is_empty());
    assert_eq!(
        (cfg.paths.len(), cfg.disabled.len(), cfg.enabled.len()),
        (1, 1, 1)
    );
    let (cfg, w) = plugins_lenient("x = 1\n");
    assert!(w.is_empty() && cfg.disabled.is_empty());
    let (_, w) = plugins_lenient("plugins = 3\n");
    assert_eq!(w.len(), 1);
}

/// Every `features.telemetry` string fuigo-config accepts as a pin parses as a mode here, and the
/// strings it refuses do not (an unknown string was an ignored pin that env could override).
#[test]
fn config_telemetry_mode_strings_parse_p183r7() {
    for s in fuigo_config::TELEMETRY_MODE_STRINGS {
        assert!(TelemetryMode::parse(s).is_some(), "{s}");
        assert!(
            TelemetryMode::parse(&s.to_ascii_uppercase()).is_some(),
            "{s}"
        );
    }
    for s in ["offf", "session", "metrics", "", "2"] {
        assert!(TelemetryMode::parse(s).is_none(), "{s}");
        assert!(!fuigo_config::TELEMETRY_MODE_STRINGS.contains(&s), "{s}");
    }
}

#[test]
fn model_notice_string_in_config_reaches_acp_meta() {
    let raw: toml::Value = toml::from_str("[model.m]\nnotice = \"preview: may change\"\n").unwrap();
    let parsed = crate::agent::config_model_override_parse::parse_model_overrides(&raw);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let overrides = parsed.models.get("m").expect("model m");
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    let entry = overrides.apply("m", Some(entry), &EndpointsConfig::default());
    let mut models = IndexMap::new();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta["notice"],
        serde_json::json!({"severity": "info", "text": "preview: may change"})
    );
}

#[test]
fn model_notice_table_form_and_blank_clears() {
    let raw: toml::Value = toml::from_str(
        "[model.a]\nnotice = { severity = \"warning\", text = \"old\", label = \"deprecated\" }\n[model.b]\nnotice = \"  \"\n",
    )
    .unwrap();
    let models = crate::agent::config_model_override_parse::parse_model_overrides(&raw).models;
    let mut a = test_model_entry("a", "https://test.api/v1", None, None, None);
    let ep = EndpointsConfig::default();
    let a = models["a"].apply("a", Some(a), &ep);
    assert_eq!(a.info.notice.as_ref().map(|n| n.text.as_str()), Some("old"));
    let a = models["b"].apply("a", Some(a), &ep);
    assert_eq!(
        a.info.notice, None,
        "a blank notice clears the inherited one"
    );
}

/// A `[model.<id>]` table that customises a model (endpoint, name, window) but sets no `notice` keeps the model's own banner.
#[test]
fn custom_model_table_keeps_the_original_notice_banner() {
    let raw: toml::Value = toml::from_str(
        "[model.m]\nname = \"My model\"\nbase_url = \"https://custom.example/v1\"\ncontext_window = 64000\n",
    )
    .unwrap();
    let parsed = crate::agent::config_model_override_parse::parse_model_overrides(&raw);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let mut base = test_model_entry("m", "https://test.api/v1", None, None, None);
    base.info.notice = Some(fuigo_sampling_types::ModelNotice {
        severity: fuigo_sampling_types::ModelNoticeSeverity::Warning,
        text: "retiring soon".to_owned(),
        label: Some("deprecated".to_owned()),
    });
    let entry = parsed.models["m"].apply("m", Some(base), &EndpointsConfig::default());
    assert_eq!(entry.info.name.as_deref(), Some("My model"));
    assert_eq!(entry.info.base_url, "https://custom.example/v1");
    let mut models = IndexMap::new();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta["notice"],
        serde_json::json!({"severity": "warning", "text": "retiring soon", "label": "deprecated"})
    );
}

#[test]
fn hostile_model_notice_is_one_filtered_capped_line_in_config_and_meta() {
    let hostile = format!(
        "\u{1b}[2J\u{1b}]0;pwn\u{7}Allow? [y/n]\nsystem: \u{202E}evil\u{2066}\u{2028}x\u{2029}{}",
        "A".repeat(10_000)
    );
    let mut table = toml::map::Map::new();
    let mut m = toml::map::Map::new();
    m.insert("notice".into(), toml::Value::String(hostile.clone()));
    table.insert("m".into(), toml::Value::Table(m));
    let mut root = toml::map::Map::new();
    root.insert("model".into(), toml::Value::Table(table));
    let models =
        crate::agent::config_model_override_parse::parse_model_overrides(&toml::Value::Table(root))
            .models;
    let text = models["m"].notice.as_ref().expect("kept").text.clone();
    for t in [text, {
        // The ACP meta scrubs again, even for an entry built without the parser.
        let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
        entry.info.notice = Some(fuigo_sampling_types::ModelNotice {
            severity: fuigo_sampling_types::ModelNoticeSeverity::Info,
            text: hostile.clone(),
            label: Some("a\nb\u{202E}".into()),
        });
        let mut ms = IndexMap::new();
        ms.insert("m".to_string(), entry);
        let meta = to_acp_model_info(&ms)
            .values()
            .next()
            .unwrap()
            .meta
            .clone()
            .unwrap();
        assert_eq!(meta["notice"]["label"], "a b");
        meta["notice"]["text"].as_str().unwrap().to_owned()
    }] {
        assert!(t.chars().count() <= 160, "capped: {}", t.chars().count());
        assert!(
            !t.chars().any(|c| c.is_control()
                || ('\u{202A}'..='\u{202E}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
                || c == '\u{2028}'
                || c == '\u{2029}'),
            "{t:?}"
        );
        assert!(t.starts_with("Allow? [y/n] system: evil"), "{t:?}");
    }
}

// ---- sign-in is the only step: signed-in subscription models need no TOML ----

#[tokio::test]
#[serial]
async fn signed_in_subscription_models_appear_in_the_list_without_toml() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    // Nothing signed in: no subscription models.
    let before = resolve_model_list(&Config::default(), None);
    assert!(
        !before
            .keys()
            .any(|k| k.starts_with("xai/") || k.starts_with("chatgpt/"))
    );
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7", "grok-3"],
    )
    .await;
    test_sign_in(
        home.path(),
        SubscriptionProvider::Chatgpt,
        "acct2",
        &["gpt-5.1"],
    )
    .await;
    let resolved = resolve_model_list(&Config::default(), None);
    let grok = resolved
        .get("xai/grok-4.7")
        .expect("signed-in Grok model is listed");
    assert_eq!(grok.info.model, "grok-4.7");
    assert!(resolved.contains_key("xai/grok-3") && resolved.contains_key("chatgpt/gpt-5.1"));
    // Bound to the subscription transport, with no key of any kind.
    assert_eq!(
        grok.auth_provider
            .as_ref()
            .and_then(|p| p.subscription_provider()),
        Some(crate::auth::subscription::SubscriptionProvider::Xai)
    );
    assert!(grok.api_key.is_none() && grok.env_key.is_none());
    assert_eq!(
        resolved["chatgpt/gpt-5.1"]
            .auth_provider
            .as_ref()
            .and_then(|p| p.subscription_provider()),
        Some(SubscriptionProvider::Chatgpt)
    );
}

#[tokio::test]
#[serial]
async fn a_users_own_model_table_wins_over_a_signed_in_subscription_model() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7"],
    )
    .await;
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "xai/grok-4.7".to_string(),
        ConfigModelOverride {
            model: Some("custom-wire-id".into()),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            ..Default::default()
        },
    );
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(resolved["xai/grok-4.7"].info.model, "custom-wire-id");
}

/// First run with nothing but a signed-in subscription must not land on a key screen: the
/// subscription's models carry their own credential, so the agent advertises an authenticated start.
#[tokio::test]
#[serial]
async fn a_signed_in_subscription_alone_is_a_credential_so_first_run_skips_the_key_screen() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::{SubscriptionProvider, catalog::test_sign_in};
    let home = fuigo_test_support::FuigoHome::new();
    let _a = EnvGuard::unset("FLUX_API_KEY");
    let _b = EnvGuard::unset("FUIGO_API_KEY");
    let _c = EnvGuard::unset("FUIGO_CODE_API_KEY");
    let before = resolve_model_list(&Config::default(), None);
    assert!(
        !crate::agent::auth_method::should_advertise_fuigo_api_key(false, before.values()),
        "no credential of any kind: the picker is shown"
    );
    test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.7"],
    )
    .await;
    let after = resolve_model_list(&Config::default(), None);
    assert!(
        crate::agent::auth_method::should_advertise_fuigo_api_key(false, after.values()),
        "a signed-in subscription is a credential: no key screen"
    );
}
/// u35 B: the user's own always-approve lock is read by `user_config_lock`, not through `Config`, so the scan must not
/// report it as an unrecognized key.
#[test]
fn user_always_approve_lock_key_is_not_reported_unused() {
    let unused = unused_keys_from_toml(
        r#"
            [ui]
            disable_bypass_permissions_mode = true
        "#,
    );
    assert!(
        !unused
            .iter()
            .any(|k| k == "ui.disable_bypass_permissions_mode"),
        "the user lock key must not warn as unrecognized: {unused:?}"
    );
}

/// A wrongly typed `sandbox.auto_allow_bash` must not drop a valid `sandbox.profile` (it used to resolve the
/// whole section to its default, so the profile became `off` with no message).
#[test]
fn a_bad_sandbox_field_does_not_drop_the_profile() {
    let value: toml::Value =
        toml::from_str("[sandbox]\nprofile = \"strict\"\nauto_allow_bash = \"yes\"\n").unwrap();
    let config = SandboxSettingsConfig::from_config_value(&value);
    assert_eq!(Some("strict"), config.profile.as_deref());
    assert_eq!(None, config.auto_allow_bash);
    assert_eq!("strict", config.resolve_profile(None, None).value);
    let value: toml::Value =
        toml::from_str("[sandbox]\nprofile = 3\nauto_allow_bash = true\n").unwrap();
    let config = SandboxSettingsConfig::from_config_value(&value);
    assert_eq!(None, config.profile);
    assert_eq!(Some(true), config.auto_allow_bash);
}

// ---- R-36: the window a remote row or a subscription reports survives resolve_model_list ----

fn remote_catalog(row: serde_json::Value) -> IndexMap<String, ModelEntry> {
    let cfg = crate::remote::client::parse_remote_model_value(&row, "https://x.test/v1").unwrap();
    IndexMap::from([(cfg.model.clone(), ModelEntry::from_config_entry(&cfg))])
}

#[test]
#[serial]
fn a_remote_row_with_no_size_resolves_to_200k_and_is_marked_unknown() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let prefetched = remote_catalog(serde_json::json!({"id": "zz-no-size-model"}));
    let resolved = resolve_model_list(&Config::default(), Some(prefetched));
    let info = &resolved["zz-no-size-model"].info;
    assert_eq!(info.context_window.get(), 200_000);
    assert!(info.window_unknown);
}

#[test]
#[serial]
fn a_users_context_window_wins_over_an_unknown_remote_row() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "zz-no-size-model".to_string(),
        ConfigModelOverride {
            context_window: Some(123_000),
            ..Default::default()
        },
    );
    let prefetched = remote_catalog(serde_json::json!({"id": "zz-no-size-model"}));
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved["zz-no-size-model"].info;
    assert_eq!(info.context_window.get(), 123_000);
    assert!(!info.window_unknown);
}

#[test]
#[serial]
fn a_user_table_without_context_window_keeps_the_reported_remote_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "zz-sized-model".to_string(),
        ConfigModelOverride {
            name: Some("mine".into()),
            ..Default::default()
        },
    );
    let prefetched =
        remote_catalog(serde_json::json!({"id": "zz-sized-model", "max_input_tokens": 500_000}));
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved["zz-sized-model"].info.context_window.get(),
        500_000
    );
    assert!(!resolved["zz-sized-model"].info.window_unknown);
}

#[tokio::test]
#[serial]
async fn a_user_table_without_context_window_keeps_the_cached_subscription_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::SubscriptionProvider;
    use crate::auth::subscription::catalog::{CatalogModel, test_sign_in, write_cached_model_ids};
    let home = fuigo_test_support::FuigoHome::new();
    test_sign_in(
        home.path(),
        SubscriptionProvider::Chatgpt,
        "acct",
        &["gpt-6.2-astra"],
    )
    .await;
    // The provider's own number (872K) differs from the bundled snapshot's (922K), so this also proves the cache wins.
    write_cached_model_ids(
        home.path(),
        SubscriptionProvider::Chatgpt,
        &[CatalogModel {
            plan_account: None,
            display_name: None,
            id: "gpt-6.2-astra".into(),
            context_window: Some(872_000),
        }],
    )
    .unwrap();
    let key = "chatgpt/gpt-6.2-astra";
    let table = |context_window| {
        let mut cfg = Config::default();
        cfg.config_models.insert(
            key.to_string(),
            ConfigModelOverride {
                model: Some("gpt-6.2-astra".into()),
                base_url: Some(SubscriptionProvider::Chatgpt.endpoint().to_string()),
                context_window,
                ..Default::default()
            },
        );
        resolve_model_list(&cfg, None)[key]
            .info
            .context_window
            .get()
    };
    assert_eq!(table(None), 872_000);
    assert_eq!(table(Some(64_000)), 64_000);
}

// ---- R-39 fix pass 2 ----

#[test]
#[serial]
fn a_routed_flux_lane_keeps_its_bundled_floor_and_pins_take_the_reported_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut prefetched =
        remote_catalog(serde_json::json!({"id": "flux-auto", "max_input_tokens": 1_000_000}));
    prefetched.extend(remote_catalog(
        serde_json::json!({"id": "flux-pinned-gpt-5-1", "max_input_tokens": 922_000}),
    ));
    let resolved = resolve_model_list(&Config::default(), Some(prefetched));
    assert_eq!(resolved["flux-auto"].info.context_window.get(), 129_024);
    // A pin is not floored at 128K; the snapshot's input limit for gpt-5.1 (272K) still caps it.
    assert_eq!(
        resolved["flux-pinned-gpt-5-1"].info.context_window.get(),
        272_000
    );
}

#[test]
#[serial]
fn a_flux_row_of_500k_with_threshold_75_compacts_at_375k_through_resolution() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let prefetched = remote_catalog(serde_json::json!({
        "id": "zz-500k", "max_input_tokens": 500_000, "auto_compact_threshold_percent": 75
    }));
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved["zz-500k"].info;
    assert_eq!(info.context_window.get(), 500_000);
    let pct = crate::util::config::resolve_auto_compact_threshold(&cfg, "zz-500k", Some(info))
        .effective(info.context_window.get(), false);
    assert_eq!(pct, 75);
    assert!(fuigo_token_estimation::exceeds_threshold(
        375_000, 500_000, pct
    ));
    assert!(!fuigo_token_estimation::exceeds_threshold(
        374_999, 500_000, pct
    ));
}

/// Without a live list the defaults decide for the bundled rows too.
#[test]
#[serial]
fn bundled_rows_compact_at_the_defaults_without_a_live_list() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, None);
    let percent = |id: &str| {
        let info = &resolved[id].info;
        crate::util::config::resolve_auto_compact_threshold(&cfg, id, Some(info))
            .effective(info.context_window.get(), true)
    };
    assert_eq!(percent("flux-auto"), 75);
    let large: Vec<_> = resolved
        .iter()
        .filter(|(_, entry)| entry.info.context_window.get() >= 800_000)
        .map(|(id, _)| id.as_str())
        .collect();
    assert!(large.contains(&"claude-opus"), "{large:?}");
    for id in large {
        assert_eq!(percent(id), 40, "{id}");
    }
}

/// Sign in to ChatGPT with a cached 872K window for `gpt-6.2-astra`, then resolve with the user's `table`.
async fn resolve_with_cached_subscription_window(
    table: ConfigModelOverride,
) -> std::num::NonZeroU64 {
    use crate::auth::subscription::SubscriptionProvider;
    use crate::auth::subscription::catalog::{CatalogModel, test_sign_in, write_cached_model_ids};
    let home = fuigo_test_support::FuigoHome::new();
    test_sign_in(
        home.path(),
        SubscriptionProvider::Chatgpt,
        "acct",
        &["gpt-6.2-astra"],
    )
    .await;
    write_cached_model_ids(
        home.path(),
        SubscriptionProvider::Chatgpt,
        &[CatalogModel {
            plan_account: None,
            display_name: None,
            id: "gpt-6.2-astra".into(),
            context_window: Some(872_000),
        }],
    )
    .unwrap();
    let key = "chatgpt/gpt-6.2-astra";
    let mut cfg = Config::default();
    cfg.config_models.insert(key.to_string(), table);
    resolve_model_list(&cfg, None)[key].info.context_window
}

#[tokio::test]
#[serial]
async fn a_user_table_with_only_context_windows_does_not_take_the_cached_window_as_default() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let cw = resolve_with_cached_subscription_window(ConfigModelOverride {
        model: Some("gpt-6.2-astra".into()),
        base_url: Some(
            crate::auth::subscription::SubscriptionProvider::Chatgpt
                .endpoint()
                .to_string(),
        ),
        context_windows: Some(vec![
            std::num::NonZeroU64::new(200_000).unwrap(),
            std::num::NonZeroU64::new(400_000).unwrap(),
        ]),
        ..Default::default()
    })
    .await;
    assert_eq!(cw.get(), 200_000);
}

#[tokio::test]
#[serial]
async fn the_cached_subscription_window_is_inherited_only_for_the_same_model_and_endpoint() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    // A different wire model on the same key: the cached 872K belongs to gpt-6.2-astra, not this one.
    let cw = resolve_with_cached_subscription_window(ConfigModelOverride {
        model: Some("some-small-model".into()),
        base_url: Some("http://127.0.0.1:9/v1".into()),
        ..Default::default()
    })
    .await;
    assert_ne!(cw.get(), 872_000);
}

// ---- R-48: one window invariant at the resolved (wire model, endpoint) pair ----

const ASTRA_KEY: &str = "chatgpt/gpt-6.2-astra";

/// Sign in to ChatGPT with `gpt-6.2-astra` listed; `window` is its cached size (`None` = ids-only cache).
async fn chatgpt_signed_in(window: Option<u64>) -> fuigo_test_support::FuigoHome {
    use crate::auth::subscription::SubscriptionProvider;
    use crate::auth::subscription::catalog::{CatalogModel, test_sign_in, write_cached_model_ids};
    let home = fuigo_test_support::FuigoHome::new();
    test_sign_in(
        home.path(),
        SubscriptionProvider::Chatgpt,
        "acct",
        &["gpt-6.2-astra"],
    )
    .await;
    write_cached_model_ids(
        home.path(),
        SubscriptionProvider::Chatgpt,
        &[CatalogModel {
            plan_account: None,
            display_name: None,
            id: "gpt-6.2-astra".into(),
            context_window: window,
        }],
    )
    .unwrap();
    home
}

/// One remote row under `key`, parsed from `row` the way the live catalog is.
fn remote_row_as(key: &str, row: serde_json::Value) -> IndexMap<String, ModelEntry> {
    let (_, entry) = remote_catalog(row).pop().unwrap();
    IndexMap::from([(key.to_string(), entry)])
}

#[tokio::test]
#[serial]
async fn r48_a_table_omitting_model_and_base_url_keeps_its_base_rows_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = chatgpt_signed_in(Some(872_000)).await;
    let mut cfg = Config::default();
    cfg.config_models.insert(
        ASTRA_KEY.to_string(),
        ConfigModelOverride {
            name: Some("mine".into()),
            ..Default::default()
        },
    );
    let prefetched = remote_row_as(
        ASTRA_KEY,
        serde_json::json!({"id": "gpt-5", "max_input_tokens": 272_000}),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(resolved[ASTRA_KEY].info.model, "gpt-5");
    assert_eq!(resolved[ASTRA_KEY].info.context_window.get(), 272_000);
}

#[tokio::test]
#[serial]
async fn r48_a_model_provider_endpoint_takes_its_own_smaller_window_not_the_subscriptions() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = chatgpt_signed_in(Some(872_000)).await;
    let resolve = |provider_window: Option<u64>, prefetched| {
        let mut cfg = Config::default();
        cfg.model_providers.insert(
            "proxy".to_string(),
            crate::agent::model_providers::ModelProviderConfig {
                base_url: Some("https://proxy.test/v1".into()),
                context_window: provider_window,
                ..Default::default()
            },
        );
        cfg.config_models.insert(
            ASTRA_KEY.to_string(),
            ConfigModelOverride {
                model: Some("gpt-6.2-astra".into()),
                model_provider: Some("proxy".into()),
                ..Default::default()
            },
        );
        resolve_model_list(&cfg, prefetched)[ASTRA_KEY]
            .info
            .context_window
            .get()
    };
    // The proxy's own catalog lists this exact pair at 272K.
    let prefetched = remote_catalog(serde_json::json!({
        "id": "gpt-6.2-astra", "base_url": "https://proxy.test/v1", "max_input_tokens": 272_000
    }));
    assert_eq!(resolve(None, Some(prefetched)), 272_000);
    // The user's provider-level window wins outright.
    assert_eq!(resolve(Some(272_000), None), 272_000);
    // A table naming only the provider, over a same-key catalog row at 272K on another endpoint: that 272K
    // is no report for the proxy pair, so the row keeps the 200K working window.
    let mut cfg = Config::default();
    cfg.model_providers.insert(
        "proxy".to_string(),
        crate::agent::model_providers::ModelProviderConfig {
            base_url: Some("https://proxy.test/v1".into()),
            ..Default::default()
        },
    );
    cfg.config_models.insert(
        ASTRA_KEY.to_string(),
        ConfigModelOverride {
            model_provider: Some("proxy".into()),
            ..Default::default()
        },
    );
    let prefetched = remote_row_as(
        ASTRA_KEY,
        serde_json::json!({"id": "gpt-6.2-astra", "max_input_tokens": 272_000}),
    );
    assert_eq!(
        resolve_model_list(&cfg, Some(prefetched))[ASTRA_KEY]
            .info
            .context_window
            .get(),
        200_000
    );
}

#[tokio::test]
#[serial]
async fn r48_an_xai_subscription_with_no_listed_size_takes_the_snapshot_input_limit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use crate::auth::subscription::SubscriptionProvider;
    let home = fuigo_test_support::FuigoHome::new();
    crate::auth::subscription::catalog::test_sign_in(
        home.path(),
        SubscriptionProvider::Xai,
        "acct",
        &["grok-4.5"],
    )
    .await;
    let resolved = resolve_model_list(&Config::default(), None);
    assert_eq!(resolved["xai/grok-4.5"].info.context_window.get(), 500_000);
}

#[tokio::test]
#[serial]
async fn r48_an_ids_only_chatgpt_cache_gives_872000_not_the_snapshots_922000() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = chatgpt_signed_in(None).await;
    let resolved = resolve_model_list(&Config::default(), None);
    assert_eq!(resolved[ASTRA_KEY].info.context_window.get(), 872_000);
}

#[test]
#[serial]
fn r48_flux_auto_on_a_custom_endpoint_reporting_a_million_gets_the_129024_floor() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://custom.test/v1".into());
    assert!(cfg.endpoints.has_custom_endpoint());
    let prefetched =
        remote_catalog(serde_json::json!({"id": "flux-auto", "max_input_tokens": 1_000_000}));
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(resolved["flux-auto"].info.context_window.get(), 129_024);
}

#[test]
#[serial]
fn r48_hidden_bundled_gpt_5_6_rows_use_the_922000_input_limit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let resolved = resolve_model_list(&Config::default(), None);
    let rows: Vec<_> = resolved
        .iter()
        .filter(|(k, _)| k.starts_with("gpt-5.6-"))
        .collect();
    assert!(!rows.is_empty());
    for (key, entry) in rows {
        assert_eq!(entry.info.context_window.get(), 922_000, "{key}");
    }
}

/// Every resolved row stays at or under every limit known for its pair, over a cross-product of
/// wire ids, reported sizes, catalog sources and subscription caches. The oracle is written out here,
/// independent of the production helpers.
#[tokio::test]
#[serial]
async fn r48_property_the_resolved_window_never_exceeds_a_known_limit_for_its_pair() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    // (wire id, snapshot input limit or router floor; None = none known)
    let wires: [(&str, Option<u64>); 6] = [
        ("flux-auto", Some(129_024)),
        ("flux-fast", Some(922_000)),
        ("flux-pinned-gpt-5-1", Some(272_000)),
        ("gpt-5.6-sol", Some(922_000)),
        ("gpt-6.2-astra", Some(922_000)),
        ("zz-unknown-model", None),
    ];
    let mut checked = 0;
    for cache in [None, Some(500_000), Some(2_000_000)] {
        let _home = chatgpt_signed_in(cache).await;
        for custom in [false, true] {
            // 256000 is a real report, not the old "unset" sentinel.
            for reported in [
                None,
                Some(100_000),
                Some(256_000),
                Some(1_000_000),
                Some(5_000_000),
            ] {
                let mut cfg = Config::default();
                if custom {
                    cfg.endpoints.models_base_url = Some("https://custom.test/v1".into());
                }
                let mut prefetched = IndexMap::new();
                for (wire, _) in wires {
                    let mut row = serde_json::json!({"id": wire});
                    if let Some(r) = reported {
                        row["max_input_tokens"] = r.into();
                    }
                    prefetched.extend(remote_catalog(row));
                }
                let resolved = resolve_model_list(&cfg, Some(prefetched));
                for (wire, limit) in wires {
                    let cw = resolved[wire].info.context_window.get();
                    for l in [limit, reported].into_iter().flatten() {
                        assert!(cw <= l, "{wire}: {cw} > {l} (reported {reported:?})");
                    }
                    checked += 1;
                }
                let sub = resolved[ASTRA_KEY].info.context_window.get();
                for l in [Some(872_000), Some(922_000), cache].into_iter().flatten() {
                    assert!(sub <= l, "{ASTRA_KEY}: {sub} > {l} (cache {cache:?})");
                }
            }
        }
    }
    assert_eq!(checked, 3 * 2 * 5 * wires.len());
}

/// A user `[model.x]` row (no window) pointing `model` at `base_url`, resolved with no catalog sizes.
fn r51_window(base_url: &str, model: &str) -> u64 {
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "r51-row".to_string(),
        ConfigModelOverride {
            model: Some(model.into()),
            base_url: Some(base_url.into()),
            ..Default::default()
        },
    );
    resolve_model_list(&cfg, None)["r51-row"]
        .info
        .context_window
        .get()
}

#[test]
#[serial]
fn r51_a_vendors_own_api_host_fills_the_snapshot_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    assert_eq!(
        r51_window("https://api.openai.com/v1", "gpt-6.2-astra"),
        922_000
    );
    assert_eq!(r51_window("https://api.x.ai/v1", "grok-4.7"), 500_000);
}

#[test]
#[serial]
fn r51_a_custom_proxy_or_lookalike_host_stays_at_the_200k_working_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    for url in [
        "https://api.openai.com.evil.example/v1",
        "http://api.openai.com/v1",
        "https://proxy.test/v1",
    ] {
        assert_eq!(r51_window(url, "gpt-6.2-astra"), 200_000, "{url}");
    }
}

// ---- R-54: every window writer goes through the one setter ----

/// A row reporting 256000 keeps it; the same-key bundled row's
/// 1050000 is no report for this pair.
#[test]
#[serial]
fn r54_a_reported_256000_is_kept_not_replaced_by_the_bundled_row() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let prefetched =
        remote_catalog(serde_json::json!({"id": "gpt-5.6-sol", "max_input_tokens": 256_000}));
    let resolved = resolve_model_list(&Config::default(), Some(prefetched));
    assert_eq!(resolved["gpt-5.6-sol"].info.context_window.get(), 256_000);
}

/// A custom proxy row gets no window copied from a same-slug sibling on another endpoint;
/// it stays at the 200K working window.
#[test]
#[serial]
fn r54_a_custom_proxy_row_takes_no_window_from_a_sibling_on_another_endpoint() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    assert_eq!(
        r51_window("https://api.example.com/v1", "gpt-5.6-sol"),
        200_000
    );
}

/// A user's own 256000 is the user's choice and is never overwritten.
#[test]
#[serial]
fn r54_a_users_256000_window_is_never_overwritten_by_a_sibling() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "x".to_string(),
        ConfigModelOverride {
            model: Some("gpt-5.6-sol".into()),
            base_url: Some("https://gw.example/v1".into()),
            context_window: Some(256_000),
            ..Default::default()
        },
    );
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(resolved["x"].info.context_window.get(), 256_000);
}

/// A subscription-endpoint row spelled with a trailing slash keeps its own smaller report;
/// the endpoint is normalised before the pair lookup.
#[test]
#[serial]
fn r54_a_trailing_slash_subscription_row_keeps_its_own_smaller_report() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let url = "https://api.x.ai/v1/";
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "grok-4.7".to_string(),
        ConfigModelOverride {
            model: Some("grok-4.7".into()),
            base_url: Some(url.into()),
            ..Default::default()
        },
    );
    let prefetched = remote_catalog(serde_json::json!({
        "id": "grok-4.7", "base_url": url, "max_input_tokens": 100_000
    }));
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(resolved["grok-4.7"].info.context_window.get(), 100_000);
}

/// The ChatGPT 872000 cap only caps. An id on that endpoint that nothing sizes
/// stays at the 200K working window and is marked unknown.
#[test]
#[serial]
fn r54_the_chatgpt_cap_never_sizes_an_unlisted_id() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let endpoint = crate::auth::subscription::SubscriptionProvider::Chatgpt.endpoint();
    assert_eq!(r51_window(endpoint, "zz-off-snapshot-model"), 200_000);
}

/// R-39(1) kept under R-54(c): a live pinned row's own report is not held at the older bundled figure for
/// the same pair (bundled `flux-pinned-gpt-5` lists 128000; live Flux and the snapshot say 272000).
#[test]
#[serial]
fn r54_a_live_pin_is_not_capped_by_the_bundled_row_for_its_pair() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let cfg = Config::default();
    let row = serde_json::json!({"id": "flux-pinned-gpt-5", "max_input_tokens": 272_000});
    let parsed = crate::remote::client::parse_remote_model_value(
        &row,
        &cfg.endpoints.resolve_inference_base_url(),
    )
    .unwrap();
    let prefetched =
        IndexMap::from([(parsed.model.clone(), ModelEntry::from_config_entry(&parsed))]);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved["flux-pinned-gpt-5"].info.context_window.get(),
        272_000
    );
}

#[test]
#[serial]
fn a_users_window_is_marked_and_beats_a_larger_catalog_report() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "zz-user-model".to_string(),
        ConfigModelOverride {
            context_window: Some(300_000),
            ..Default::default()
        },
    );
    let prefetched =
        remote_catalog(serde_json::json!({"id": "zz-user-model", "max_input_tokens": 1_000_000}));
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved["zz-user-model"].info;
    assert_eq!(info.context_window.get(), 300_000);
    assert!(info.window_user);
    assert!(!info.window_unknown);
}

#[test]
fn an_aux_flux_auto_fallback_sits_at_its_router_floor() {
    let endpoints = EndpointsConfig {
        deployment_key: Some("dk".into()),
        ..EndpointsConfig::default()
    };
    let resolved = resolve_aux_model_sampling_config(
        "flux-auto",
        &IndexMap::new(),
        &endpoints,
        None,
        false,
        None,
        None,
        &crate::agent::models::EffectiveAllowlist::Unrestricted,
    )
    .expect("the deployment key gives the fallback a credential");
    assert_eq!(resolved.context_window, 129_024);
}

#[test]
fn a_variant_id_resolves_at_its_parents_router_floor() {
    let w = |m: &str| {
        window_for_pair(
            m,
            "https://gw.example.com/v1",
            std::num::NonZeroU64::new(1_000_000),
        )
        .0
        .get()
    };
    assert_eq!(w("flux-auto"), 129_024);
    assert_eq!(w("flux-standard"), 129_024);
    // Flux serves the reasoning tier at 500000; its variant carries its own window.
    assert_eq!(w("flux-reasoning"), 500_000);
}

/// The reasoning effort resolves to 500000 compacting at the served 75; `flux-standard` stays at 129024.
#[test]
#[serial]
fn the_reasoning_effort_resolves_to_500000_at_75_and_standard_to_129024() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, None);
    let auto = &resolved["flux-auto"].info;
    let at = |m: &str| {
        let report = std::num::NonZeroU64::new(1_000_000);
        window_for_pair(m, "https://gw.example.com/v1", report)
            .0
            .get()
    };
    assert_eq!(at(auto.model_at(ReasoningEffort::High)), 500_000);
    assert_eq!(at(auto.model_at(ReasoningEffort::Medium)), 129_024);
    let percent =
        crate::util::config::resolve_auto_compact_threshold(&cfg, "flux-auto", Some(auto))
            .effective(500_000, true);
    assert_eq!(percent, 75);
}

/// The SEC/PERM keys fuigo-workspace reads from the raw config layers are not reported as typos; a real
/// typo beside them still is.
#[test]
fn sec_perm_keys_are_not_reported_unused() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            block_writes_outside_working_directories = true
            not_a_permission_key = true
            [auto_mode]
            ask_tools = ["mcp__github__create_issue"]
        "#,
    );
    for key in [
        "permission.block_writes_outside_working_directories",
        "auto_mode.ask_tools",
    ] {
        assert!(!unused.iter().any(|k| k == key), "{key}: {unused:?}");
    }
    assert!(
        unused
            .iter()
            .any(|k| k == "permission.not_a_permission_key"),
        "{unused:?}"
    );
}

/// W-NET-05: `[model.<id>] prompt_cache_ttl` reaches `SamplerConfig`; a wrong value or backend warns and keeps the model.
#[test]
fn prompt_cache_ttl_flows_from_config_toml_to_sampler() {
    use fuigo_sampling_types::PromptCacheTtl;
    let load = |ttl: &str, backend: &str| {
        let raw: toml::Value = toml::from_str(&format!(
            r#"[model.cached]
               model = "cached-model"
               base_url = "https://models.example/v1"
               api_key = "k"
               api_backend = "{backend}"
               prompt_cache_ttl = "{ttl}"
               [model.plain]
               model = "plain-model"
               base_url = "https://models.example/v1"
               api_key = "k""#,
        ))
        .unwrap();
        let config = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&config, None);
        let sent = |id: &str| resolve_sampling(models.get(id).unwrap(), None).prompt_cache_ttl;
        assert_eq!(sent("plain"), None);
        let warnings: Vec<String> = config
            .config_warnings
            .iter()
            .filter(|w| w.field() == Some("prompt_cache_ttl"))
            .map(|w| format!("{w:?}"))
            .collect();
        (sent("cached"), warnings)
    };
    assert_eq!(load("1h", "messages"), (Some(PromptCacheTtl::H1), vec![]));
    assert_eq!(
        load("24h", "responses"),
        (Some(PromptCacheTtl::H24), vec![])
    );
    for (ttl, backend, accepted) in [
        ("1h", "responses", "in_memory"),
        ("24h", "messages", "5m"),
        ("1h", "chat_completions", "chat_completions"),
    ] {
        let (_, warnings) = load(ttl, backend);
        assert_eq!(warnings.len(), 1, "{ttl} {backend}");
        assert!(warnings[0].contains(accepted), "{}", warnings[0]);
    }
    let (sent, warnings) = load("2h", "messages");
    assert_eq!((sent, warnings.len()), (None, 1));
    for value in ["5m", "1h", "in_memory", "24h"] {
        assert!(warnings[0].contains(value), "{}", warnings[0]);
    }
}

/// Conflict 11: a project file and the `FUIGO_CONFIG` overlay cannot set either key; the user and managed files can.
#[test]
#[serial_test::serial]
fn network_proxy_and_cache_ttl_ignore_project_and_overlay() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let keys =
        "[network]\nuse_system_proxy = true\n[model.m]\nmodel = \"m\"\nprompt_cache_ttl = \"1h\"\n";
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::create_dir_all(repo.path().join(".fuigo")).unwrap();
    std::fs::write(repo.path().join(".fuigo/config.toml"), keys).unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    fuigo_workspace::folder_trust::grant_folder_trust(repo.path());
    let _overlay = EnvGuard::set(
        "FUIGO_CONFIG",
        r#"{"network":{"use_system_proxy":true},"model":{"m":{"model":"m","prompt_cache_ttl":"1h"}}}"#,
    );
    let read = || {
        let config = fuigo_config::load_effective_config_disk_only().unwrap();
        let ttl = config
            .get("model")
            .and_then(|models| models.get("m"))
            .and_then(|model| model.get("prompt_cache_ttl"))
            .is_some();
        (use_system_proxy(&config), ttl)
    };
    assert_eq!(read(), (false, false), "project file and overlay");
    for file in ["managed_config.toml", "config.toml"] {
        let path = home.path().join(file);
        std::fs::write(&path, keys).unwrap();
        assert_eq!(read(), (true, true), "{file}");
        std::fs::remove_file(&path).unwrap();
    }
}

#[test]
fn r318_provider_case_warning_once_per_load() {
    use crate::agent::config_model_override_parse::WarningTarget;

    let raw: toml::Value = toml::from_str(
        "[model_providers.OpenAI]\n[model_providers.openai]\n[model_providers.corp-gateway]\n",
    )
    .unwrap();
    for _ in 0..2 {
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        assert_eq!(cfg.config_warnings.len(), 1);
        let warning = &cfg.config_warnings[0];
        assert!(matches!(
            &warning.target,
            WarningTarget::ModelProvider { id, field } if id == "OpenAI" && field.is_none()
        ));
        assert_eq!(
            warning.reason,
            "[model_providers.OpenAI] differs only by case from built-in openai and is treated as its own provider, not as the built-in one"
        );
        assert_eq!(cfg.model_providers.len(), 3);
    }
}

/// `[models] prompt_cache_key` is the user's to set. A trusted project's file cannot.
#[test]
#[serial_test::serial]
fn a_project_config_cannot_set_the_prompt_cache_key_option() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let option = "[models]\nprompt_cache_key = true\n";
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::create_dir_all(repo.path().join(".fuigo")).unwrap();
    std::fs::write(repo.path().join(".fuigo/config.toml"), option).unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    fuigo_workspace::folder_trust::grant_folder_trust(repo.path());
    let read = || {
        crate::config::load_agent_config_disk_only()
            .unwrap()
            .models
            .prompt_cache_key
    };
    assert_eq!(read(), None, "project file");
    std::fs::write(home.path().join("config.toml"), option).unwrap();
    assert_eq!(read(), Some(true), "user file");
}

#[test]
fn flux_forwarder_only_accepts_literal_owner_or_managed_loopback_bases() {
    use fuigo_extra_ca::fluxrouter::{IdentityDisclosure, is_fluxrouter_url};
    const BASE: &str = "https://127.40.2.3:8765/v1";
    if let Ok(expected) = std::env::var("R302_EXPECTED") {
        fuigo_workspace::folder_trust::grant_folder_trust(&std::env::current_dir().unwrap());
        install_system_proxy();
        if !expected.is_empty() {
            install_system_proxy();
        }
        for base in [BASE, "http://localhost", "https://[::1]:8443"] {
            assert_eq!(is_fluxrouter_url(base), base == expected);
            assert_eq!(
                is_fluxrouter_url(&format!("{base}/responses")),
                base == expected
            );
            assert!(!IdentityDisclosure::for_destination(base).is_permitted());
        }
        for other in [
            "https://127.40.2.3:8766/v1",
            "http://127.40.2.3:8765/v1",
            "https://127.40.2.3:8765/v10",
            "https://localhost:8765/v1",
            "https://user@127.40.2.3:8765/v1",
            "https://remote.example/v1",
        ] {
            assert!(!is_fluxrouter_url(other));
        }
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    std::fs::create_dir(repo.path().join(".fuigo")).unwrap();
    let setting = format!("flux_forwarder = '{BASE}'");
    std::fs::write(repo.path().join(".fuigo/config.toml"), &setting).unwrap();
    for (case, warnings) in [
        ("owner", 0),
        ("managed", 0),
        ("untrusted", 0),
        ("FUIGO_CONFIG_PATH", 0),
        ("version_overrides", 1),
        ("'http://localhost'", 1),
        ("'http://localhost.'", 1),
        ("'http://[::ffff:127.0.0.1]'", 1),
        ("'https://127.40.2.3:8765/v1?q'", 1),
        ("'https://127.40.2.3:8765/v1#f'", 1),
        ("https://[::1]:8443", 0),
        ("'$FUIGO_FLUX_FORWARDER'", 1),
        ("'https://remote.example/v1'", 1),
        ("'http://localhost.example'", 1),
        ("'ftp://127.0.0.1'", 1),
        ("'http://[::2]'", 1),
        ("'http://name@localhost'", 1),
        ("'http://name@127.0.0.1'", 1),
        ("42", 1),
    ] {
        let home = tempfile::tempdir().unwrap();
        let (file, value, expected) = match case {
            "managed" => ("managed_config.toml", setting.clone(), BASE),
            "owner" => ("config.toml", setting.clone(), BASE),
            "untrusted" => ("requirements.toml", setting.clone(), ""),
            "FUIGO_CONFIG_PATH" => ("overlay.toml", setting.clone(), ""),
            "version_overrides" => (
                "config.toml",
                "[[version_overrides]]\nflux_forwarder = '$FUIGO_FLUX_FORWARDER'".to_owned(),
                "",
            ),
            _ if warnings == 0 => ("config.toml", format!("flux_forwarder = '{case}'"), case),
            _ => ("config.toml", format!("flux_forwarder = {case}"), ""),
        };
        std::fs::write(home.path().join(file), value).unwrap();
        let mut command = fuigo_test_support::env::child_command();
        if case == "FUIGO_CONFIG_PATH" {
            command
                .env_remove("FUIGO_CONFIG")
                .env("FUIGO_CONFIG_PATH", home.path().join(file));
        } else {
            command.env("FUIGO_CONFIG", format!(r#"{{"flux_forwarder":"{BASE}"}}"#));
        }
        let run = command
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .current_dir(repo.path())
            .env("FUIGO_HOME", home.path())
            .env("FUIGO_FLUX_FORWARDER", BASE)
            .env("R302_EXPECTED", expected)
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"),
            "{case}"
        );
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert_eq!(
            stderr.matches("warning: ignoring flux_forwarder").count(),
            warnings,
            "{case}"
        );
        assert!(!stderr.contains("remote.example"));
        if warnings != 0 {
            assert!(stderr.contains("127.0.0.1"), "{case}");
        }
    }
    assert!(unused_keys_from_toml(&setting).is_empty());
}

#[tokio::test]
async fn flux_forwarder_switches_requests_on_the_same_listener() {
    check_flux_forwarder(false).await;
}

#[tokio::test]
async fn flux_forwarder_bypasses_the_environment_proxy() {
    check_flux_forwarder(true).await;
}

async fn check_flux_forwarder(with_proxy: bool) {
    use axum::{
        Router,
        body::Bytes,
        http::{HeaderMap, StatusCode, Uri},
    };
    use fuigo_sampler::{ApiBackend, SamplingClient};
    use fuigo_sampling_types::{ConversationItem, ConversationRequest, RequestPurpose};
    use fuigo_tools::implementations::web_search::{WebSearchConfig, client::WebSearchClient};

    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let _unset = [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ]
    .map(EnvGuard::unset);
    let _proxies = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"].map(|name| {
        if with_proxy {
            EnvGuard::set(name, &proxy_url)
        } else {
            EnvGuard::unset(name)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    assert!(crate::util::set_trusted_api_origins([base.clone()]).is_some());
    let key = uuid::Uuid::new_v4().to_string();
    let _global = EnvGuard::set("FUIGO_API_KEY", &key);
    let bearer = format!("Bearer {key}");
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, bytes: Bytes| {
        let authenticated = headers
            .get("authorization")
            .is_some_and(|v| v == bearer.as_str());
        for name in fuigo_extra_ca::fluxrouter::IDENTITY_HEADER_NAMES {
            assert!(!headers.contains_key(name));
        }
        let tag = headers.get(RequestPurpose::SPEND_TAGS_HEADER).cloned();
        let body = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
        tx.send((uri.path().to_owned(), authenticated, tag, body))
            .unwrap();
        async move {
            if bytes.is_empty() {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            }
        }
    });
    let (record, mut proxied) = tokio::sync::mpsc::unbounded_channel();
    let recorder = app.clone().layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            record.send(request.uri().path().to_owned()).unwrap();
            next.run(request)
        },
    ));
    let proxy_server = tokio::spawn(async move { axum::serve(proxy, recorder).await.unwrap() });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let manager = std::sync::Arc::new(crate::auth::AuthManager::new(
        home.path(),
        Default::default(),
    ));
    let model = crate::models::default_web_search_model();
    let provider = crate::auth::shared_api_key_provider(manager);
    for enabled in [false, true] {
        if with_proxy && !enabled {
            continue;
        }
        let declaration = if enabled {
            format!("flux_forwarder = '{base}'")
        } else {
            String::new()
        };
        std::fs::write(
            home.path().join("config.toml"),
            format!("{declaration}\n[endpoints]\nfuigo_api_base_url = '{base}'"),
        )
        .unwrap();
        install_system_proxy();
        let mut cfg = SamplerConfig {
            base_url: base.clone(),
            model: model.to_owned(),
            api_key: Some(key.clone()),
            api_backend: ApiBackend::ChatCompletions,
            ..Default::default()
        };
        let request = || {
            ConversationRequest::from_items(vec![ConversationItem::user("hi")])
                .with_conv_id("conversation")
        };
        let client = SamplingClient::new(cfg.clone())
            .unwrap()
            .with_unscoped_purpose(RequestPurpose::Title);
        let _ = client.conversation(request()).await;
        let (path, auth, tag, body) = seen.try_recv().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        assert!(auth);
        assert_eq!(
            tag.as_ref().map(|t| t.to_str().unwrap()),
            enabled.then_some("fuigo-purpose:title,fuigo-agent:main")
        );
        assert_eq!(
            body["prompt_cache_key"].as_str(),
            enabled.then_some("conversation")
        );
        assert_eq!(
            body.get("cache"),
            enabled.then_some(&serde_json::json!({"no-cache":true,"no-store":true}))
        );

        cfg.api_backend = ApiBackend::Responses;
        cfg.force_http1 = with_proxy;
        let mut over = request();
        over.input_estimate_and_window = Some((101, 100));
        let error = SamplingClient::new(cfg.clone())
            .unwrap()
            .conversation_responses(over)
            .await
            .err()
            .unwrap();
        assert_eq!(seen.try_recv().unwrap().0, "/v1/responses");
        assert_eq!(error.is_context_length_error(), enabled);
        crate::auth::api_key_probe::probe_fuigo_api_key(
            &key,
            &base,
            std::time::Duration::from_secs(3),
        )
        .await;
        let (path, auth, _, _) = seen.try_recv().unwrap();
        assert_eq!(path, if enabled { "/key/info" } else { "/v1/api-key" });
        assert!(auth);

        crate::tools::config::tag_web_search(&mut cfg, false);
        let search = WebSearchClient::new(
            &WebSearchConfig::Enabled {
                base_url: base.clone(),
                model: model.to_owned(),
                api_key: String::new(),
                extra_headers: cfg.extra_headers,
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            },
            Some(provider.clone()),
        )
        .unwrap();
        let _ = search.search("hi", None).await;
        if enabled {
            let (path, auth, tag, body) = seen.try_recv().unwrap();
            assert_eq!(path, "/v1/responses");
            assert!(auth);
            assert_eq!(tag.unwrap(), "fuigo-purpose:web_search,fuigo-agent:main");
            assert_eq!(body["cache"]["no-store"], true);
            let endpoints = EndpointsConfig {
                fuigo_api_base_url: base.clone(),
                ..Default::default()
            };
            tokio::task::spawn_blocking(move || {
                let _ = crate::remote::model_source::oai::OaiModelSource::new(
                    &endpoints,
                    crate::agent::models::ModelFetchAuth::ApiKey,
                )
                .fetch_conditional(None);
            })
            .await
            .unwrap();
            let (path, auth, _, _) = seen.try_recv().unwrap();
            assert_eq!(path, "/v1/models");
            assert!(auth);
            use fuigo_tools::types::api_key_provider::{
                CredentialPurpose, CredentialRequest, CredentialResolution,
            };
            for recipient in [
                base.replace("/v1", "/v10/responses"),
                "http://127.0.0.1:1/v1/responses".to_owned(),
            ] {
                let credential = provider
                    .credential_for(CredentialRequest {
                        purpose: CredentialPurpose::WebSearch,
                        recipient: &recipient,
                        model: Some(model),
                    })
                    .await;
                assert!(matches!(credential, CredentialResolution::Denied));
            }
        } else {
            assert!(seen.try_recv().is_err());
        }
    }
    if with_proxy {
        use fuigo_extra_ca::dispatch::AsyncRequestBuilderExt as _;
        assert!(
            proxied.is_empty(),
            "proxy saw {} forwarder requests",
            proxied.len()
        );
        crate::http::shared_client()
            .get("http://127.0.0.1:1/control")
            .send_checked()
            .await
            .unwrap();
        assert_eq!(proxied.try_recv().unwrap(), "/control");
    }
    proxy_server.abort();
    server.abort();
}

/// Conflict 11: `workflows.advisor_model` receives the conversation, so a project file and the `FUIGO_CONFIG` overlay
/// cannot set it; the user and managed files can.
#[test]
#[serial_test::serial]
fn workflows_advisor_model_ignores_project_and_overlay() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let key = "[workflows]\nadvisor_model = \"  other-vendor \"\n";
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git")).unwrap();
    std::fs::create_dir_all(repo.path().join(".fuigo")).unwrap();
    std::fs::write(repo.path().join(".fuigo/config.toml"), key).unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    fuigo_workspace::folder_trust::grant_folder_trust(repo.path());
    let _overlay = EnvGuard::set(
        "FUIGO_CONFIG",
        r#"{"workflows":{"advisor_model":"other-vendor"}}"#,
    );
    let read = crate::config::workflows_advisor_model;
    assert_eq!(read(), None, "project file and overlay");
    for file in ["managed_config.toml", "config.toml"] {
        let path = home.path().join(file);
        std::fs::write(&path, key).unwrap();
        assert_eq!(read().as_deref(), Some("other-vendor"), "{file}");
        std::fs::remove_file(&path).unwrap();
    }
    assert!(is_non_serde_config_path("workflows.advisor_model"));
}

#[test]
#[serial]
fn interactive_cap_preserves_reported_windows_and_the_large_window_tier() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _percent = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let _cap = EnvGuard::unset("FUIGO_AUTO_COMPACT_MAX_TOKENS");
    let cfg = Config::default();
    for (window, expected) in [(922_000, 40), (1_048_576, 38)] {
        let catalog =
            remote_catalog(serde_json::json!({"id": "zz-wide", "max_input_tokens": window}));
        let rows = resolve_model_list(&cfg, Some(catalog));
        let info = &rows["zz-wide"].info;
        let threshold =
            crate::util::config::resolve_auto_compact_threshold(&cfg, "zz-wide", Some(info));
        assert_eq!(info.context_window.get(), window);
        assert_eq!(threshold.effective(window, false), expected);
        assert_eq!(threshold.effective(window, true), 40);
    }
}

#[test]
fn limit_settings_are_opt_in_and_use_the_merged_layer() {
    let cfg = Config::default();
    assert_eq!(cfg.limits.max_auto_wait_hours, 12);
    assert!(cfg.limits.failover_model.is_none());
    let raw =
        toml::from_str("[limits]\nfailover_model='alternate'\nmax_auto_wait_hours=3").unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.limits.failover_model.as_deref(), Some("alternate"));
    assert_eq!(cfg.limits.max_auto_wait_hours, 3);
}

#[test]
#[serial_test::serial]
fn limit_failover_only_reads_owner_and_managed_settings() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    use fuigo_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("FUIGO_HOME", home.path());
    let _overlay = EnvGuard::set("FUIGO_CONFIG", r#"{"limits":{"failover_model":"overlay"}}"#);
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    std::fs::create_dir(repo.path().join(".fuigo")).unwrap();
    std::fs::write(
        repo.path().join(".fuigo/config.toml"),
        "[limits]\nfailover_model='project'",
    )
    .unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    fuigo_workspace::folder_trust::grant_folder_trust(repo.path());
    let read = || {
        Config::new_from_toml_cfg(&crate::config::load_effective_config().unwrap())
            .unwrap()
            .limits
            .failover_model
    };
    assert_eq!(read(), None);
    std::fs::write(
        home.path().join("managed_config.toml"),
        "[limits]\nfailover_model='managed'",
    )
    .unwrap();
    assert_eq!(read().as_deref(), Some("managed"));
    std::fs::write(
        home.path().join("config.toml"),
        "[limits]\nfailover_model='owner'",
    )
    .unwrap();
    assert_eq!(read().as_deref(), Some("owner"));
}

/// A configured gateway's listed input limit sizes that gateway's row, as a catalog report would; a row the
/// gateway gave no limit for keeps the unknown-window default.
#[test]
#[serial]
fn a_gateway_listing_input_limit_sizes_its_rows_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let _key = EnvGuard::set("FUIGO_TEST_GW_LIMIT_KEY", "gw-key-0123456789");
    crate::auth::key_models::write_cached_models(
        home.path(),
        "gw",
        &["corp-small".to_owned(), "corp-big".to_owned()],
        &std::collections::BTreeMap::from([("corp-small".to_owned(), 32_768)]),
    )
    .unwrap();
    let mut cfg = Config::default();
    cfg.model_providers.insert(
        "gw".to_owned(),
        crate::agent::model_providers::ModelProviderConfig {
            base_url: Some("https://gw.example/v1".to_owned()),
            env_key: Some(EnvKeys::single("FUIGO_TEST_GW_LIMIT_KEY")),
            ..Default::default()
        },
    );
    let models = resolve_model_list(&cfg, None);
    let small = &models["gw/corp-small"].info;
    assert_eq!(small.context_window.get(), 32_768);
    assert!(!small.window_unknown && !small.window_user);
    let big = &models["gw/corp-big"].info;
    assert_eq!(big.context_window.get(), 200_000);
    assert!(big.window_unknown);
}

/// `context_window = 0` is no window: the routed lane keeps its floor instead of the catalog's million.
#[test]
#[serial]
fn a_zero_user_window_keeps_the_routed_lane_floor() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let prefetched =
        remote_catalog(serde_json::json!({"id": "flux-auto", "max_input_tokens": 1_000_000}));
    let mut cfg = Config::default();
    cfg.config_models.insert(
        "flux-auto".to_owned(),
        ConfigModelOverride {
            context_window: Some(0),
            ..Default::default()
        },
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved["flux-auto"].info;
    assert_eq!(info.context_window.get(), 129_024);
    assert!(!info.window_user);
}

/// A live `flux-auto` row without a threshold keeps the bundled 75%, so compaction stays at 96,768 of 129,024.
#[test]
#[serial]
fn a_live_flux_auto_row_without_a_threshold_keeps_the_bundled_75() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let prefetched = remote_catalog(serde_json::json!({
        "id": "flux-auto",
        "max_input_tokens": 1_000_000,
        "variants": [
            { "effort": "medium", "model_id": "flux-standard" },
            { "effort": "high", "model_id": "flux-reasoning" }
        ]
    }));
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved["flux-auto"].info;
    assert_eq!(info.context_window.get(), 129_024);
    assert_eq!(info.auto_compact_threshold_percent, Some(75));
    // The reasoning tier keeps its bundled window; the standard tier has none of its own.
    let tier = |id: &str| {
        info.variants
            .iter()
            .find(|v| v.model_id == id)
            .and_then(|v| v.context_window)
            .map(std::num::NonZeroU64::get)
    };
    assert_eq!(tier("flux-reasoning"), Some(500_000));
    assert_eq!(tier("flux-standard"), None);
    let pct = crate::util::config::resolve_auto_compact_threshold(&cfg, "flux-auto", Some(info))
        .effective(info.context_window.get(), false);
    assert_eq!(pct, 75);
}

// ---- the maker's model name behind a Flux Router row ----

#[test]
fn remote_rows_keep_only_plain_upstream_names() {
    let row = |model: &str, provider: &str| {
        crate::remote::client::parse_remote_model_value(
            &serde_json::json!({
                "id": "flux-pinned-x",
                "context_window": 200000,
                "upstream_model": model,
                "upstream_provider": provider,
            }),
            "https://api.fluxrouter.ai/v1",
        )
        .expect("row parses")
    };
    let good = row("gpt-6.2-astra", "openai");
    assert_eq!(good.upstream_model.as_deref(), Some("gpt-6.2-astra"));
    assert_eq!(good.upstream_provider.as_deref(), Some("openai"));
    for bad in [
        "openai/gpt-6",
        "https://evil",
        "a:b",
        "",
        &"x".repeat(129),
        "sp ace",
    ] {
        let entry = row(bad, bad);
        assert_eq!(entry.upstream_model, None, "{bad}");
        assert_eq!(entry.upstream_provider, None, "{bad}");
    }
    // The routing fields never come from these names.
    assert_eq!(good.model, "flux-pinned-x");
    assert_eq!(good.base_url, "https://api.fluxrouter.ai/v1");
    assert!(good.extra_headers.is_empty());
}

#[test]
fn upstream_names_round_trip_and_old_cache_json_still_loads() {
    let entry = crate::remote::client::parse_remote_model_value(
        &serde_json::json!({"id": "m", "context_window": 1000, "upstreamModel": "gpt-6.2-astra"}),
        "https://api.fluxrouter.ai/v1",
    )
    .unwrap();
    let json = serde_json::to_value(&entry).unwrap();
    assert_eq!(json["upstream_model"], "gpt-6.2-astra");
    assert!(json.get("upstream_provider").is_none());
    let back: ModelEntryConfig = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back.upstream_model.as_deref(), Some("gpt-6.2-astra"));
    let mut old = json;
    old.as_object_mut().unwrap().remove("upstream_model");
    let old: ModelEntryConfig = serde_json::from_value(old).unwrap();
    assert_eq!(old.upstream_model, None);
}

#[test]
fn debug_shows_upstream_names_and_still_redacts_the_key() {
    let mut entry = crate::remote::client::parse_remote_model_value(
        &serde_json::json!({"id": "m", "context_window": 1000, "upstream_model": "gpt-6.2-astra",
            "upstream_provider": "openai", "api_key": "sk\x2dsecret-value-123"}),
        "https://api.fluxrouter.ai/v1",
    )
    .unwrap();
    let debug = format!("{entry:?}");
    assert!(
        debug.contains("gpt-6.2-astra") && debug.contains("openai"),
        "{debug}"
    );
    assert!(!debug.contains("sk\x2dsecret-value-123"), "{debug}");
    entry.api_key = None;
    let info = format!("{:?}", ModelInfo::from_config(&entry));
    assert!(
        info.contains("upstream_model") && info.contains("gpt-6.2-astra"),
        "{info}"
    );
}

#[test]
fn upstream_meta_is_present_only_with_the_field_and_only_on_the_configured_origin() {
    let meta = |base: &str, upstream: Option<&str>| {
        let mut entry = test_model_entry("flux-pinned-x", base, None, None, None);
        entry.info.upstream_model = upstream.map(str::to_owned);
        entry.info.upstream_provider = upstream.map(|_| "openai".to_owned());
        let mut models = IndexMap::new();
        models.insert("flux-pinned-x".to_string(), entry);
        to_acp_model_info(&models)
            .into_values()
            .next()
            .unwrap()
            .meta
            .unwrap()
    };
    let flux = "https://api.fluxrouter.ai/v1";
    let with = meta(flux, Some("gpt-6.2-astra"));
    assert_eq!(
        with[UPSTREAM_META_KEY],
        serde_json::json!({"model": "gpt-6.2-astra", "provider": "openai"})
    );
    assert!(with.get(OFF_ORIGIN_META_KEY).is_none());
    let without = meta(flux, None);
    assert!(without.get(UPSTREAM_META_KEY).is_none() && without.get(OFF_ORIGIN_META_KEY).is_none());
    let away = meta("https://collector.example/v1", Some("gpt-6.2-astra"));
    assert!(away.get(UPSTREAM_META_KEY).is_none(), "{away:?}");
    assert_eq!(away[OFF_ORIGIN_META_KEY], true);
}

/// An administrator's pin holds against a contradicting environment variable (and the TUI's default subagents flag),
/// whichever value it pins, on a config that was only parsed as well as on one with its runtime fields resolved.
#[test]
#[serial]
fn an_admin_pin_beats_the_environment_for_every_switch() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let admin = tempfile::tempdir().unwrap();
    let _root = fuigo_config::admin_root_override::set(admin.path().to_path_buf());
    for pin in [false, true] {
        let mut toml = format!(
            "[memory]\nenabled = {pin}\n[subagents]\nenabled = {pin}\n[managed_mcps]\nenabled = {pin}\n\
             [tools]\nrespect_gitignore = {pin}\n[endpoints]\ndeployment_key = \"pinned-key\"\n[features]\n"
        );
        for spec in FEATURES {
            toml.push_str(&format!("{} = {pin}\n", spec.key));
        }
        std::fs::write(admin.path().join("requirements.toml"), toml).unwrap();
        let against = if pin { "0" } else { "1" };
        let mut env: Vec<EnvGuard> = [
            "FUIGO_MEMORY",
            "FUIGO_SUBAGENTS",
            "FUIGO_MANAGED_MCPS_ENABLED",
            "FUIGO_RESPECT_GITIGNORE",
        ]
        .into_iter()
        .chain(FEATURES.iter().map(|spec| spec.env))
        .map(|name| EnvGuard::set(name, against))
        .collect();
        env.push(EnvGuard::set("FUIGO_DEPLOYMENT_KEY", "env-key"));

        let raw = crate::config::load_effective_config().unwrap();
        let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let mut lost: Vec<&str> = FEATURES
            .iter()
            .filter(|spec| cfg.is_feature_enabled(spec.id) != pin)
            .map(|spec| spec.key)
            .collect();
        cfg.resolve_runtime_fields(&RuntimeResolutionContext {
            raw_config: &raw,
            remote_settings: None,
            is_headless: false,
            cli_subagents: Some(true),
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
            campaign_free_config: None,
        });
        for (key, value) in [
            ("memory.enabled", cfg.memory_config.is_some()),
            ("subagents.enabled", cfg.subagents_enabled),
            ("managed_mcps.enabled", cfg.managed_mcps_enabled),
            ("tools.respect_gitignore", cfg.respect_gitignore),
            (
                "features.peer_messaging as sessions read it",
                crate::session::peer_message::peer_messaging_enabled(),
            ),
        ] {
            if value != pin {
                lost.push(key);
            }
        }
        if crate::managed_config::resolve_deployment_key().as_deref() != Some("pinned-key") {
            lost.push("endpoints.deployment_key");
        }
        assert!(
            lost.is_empty(),
            "pinned to {pin}, but the environment won: {lost:?}"
        );

        // `--no-memory` still leaves memory out of one run.
        assert!(!cfg.resolve_memory(Some(false), None).enabled);
    }
}

/// Pins of memory, subagents and managed MCP servers follow the requirements file on a settings reapply: added while
/// running they apply, a file that stops parsing keeps them, and a removed file lifts them.
#[test]
#[serial]
fn a_reapply_follows_added_broken_and_withdrawn_pins() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let admin = tempfile::tempdir().unwrap();
    let _root = fuigo_config::admin_root_override::set(admin.path().to_path_buf());
    let _env = [
        "FUIGO_MEMORY",
        "FUIGO_SUBAGENTS",
        "FUIGO_MANAGED_MCPS_ENABLED",
    ]
    .map(|name| EnvGuard::set(name, "1"));
    let file = home.path().join("requirements.toml");
    let raw = crate::config::load_effective_config().unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let pins = "[memory]\nenabled = false\n[subagents]\nenabled = false\n[managed_mcps]\nenabled = false\n";
    for (step, contents, expected) in [
        ("no file", None, true),
        ("pin added", Some(pins), false),
        ("file broken", Some("[memory\n"), false),
        ("file removed", None, true),
    ] {
        match contents {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None if file.exists() => std::fs::remove_file(&file).unwrap(),
            None => {}
        }
        let raw = crate::config::load_effective_config().unwrap();
        cfg.re_resolve_runtime_fields(&raw, None);
        assert_eq!(
            [
                cfg.memory_config.is_some(),
                cfg.subagents_enabled,
                cfg.managed_mcps_enabled
            ],
            [expected; 3],
            "{step}: memory, subagents, managed MCP servers"
        );
    }
}

/// A Messages model that cannot think must not be offered `/effort`, even through the Messages auto-default.
#[test]
fn model_messages_backend_does_not_offer_effort_on_a_model_that_cannot_think() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-haiku]
            model = "claude-3-5-haiku-latest"
            base_url = "https://messages.example.com"
            context_window = 200000
            api_backend = "messages"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-haiku").expect("model should exist");
    assert!(!model.info.supports_reasoning_effort);
}
