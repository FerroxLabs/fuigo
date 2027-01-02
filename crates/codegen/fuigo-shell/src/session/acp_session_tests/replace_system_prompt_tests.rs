//! Actor-path coverage for `handle_replace_system_prompt`, the resident-reconnect `systemPromptOverride` sync.
//! The head swap itself is unit-tested in `fuigo_chat_state` (`conversation_util` and the actor tests).
//! These tests cover only what is unique to the `SessionActor` path: the end-to-end swap and the `preserve_inherited_system` skip.

use fuigo_sampling_types::conversation::ConversationItem;

use super::support::create_test_actor;
use super::{PersistenceMsg, SessionActor};

fn head_text(conv: &[ConversationItem]) -> Option<String> {
    match conv.first() {
        Some(ConversationItem::System(sys)) => Some(sys.content.to_string()),
        _ => None,
    }
}

async fn actor_with_history(history: Vec<ConversationItem>) -> SessionActor {
    let (gateway_tx, _grx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _prx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.chat_state_handle.replace_conversation(history);
    actor
}

#[tokio::test(flavor = "current_thread")]
async fn handle_replace_system_prompt_replaces_head_and_preserves_turns() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_history(vec![
                ConversationItem::system("composer default"),
                ConversationItem::user("hi"),
                ConversationItem::assistant("yo"),
            ])
            .await;

            actor
                .handle_replace_system_prompt("client override".to_string())
                .await;

            let conv = actor.chat_state_handle.get_conversation().await;
            assert_eq!(head_text(&conv).as_deref(), Some("client override"));
            assert_eq!(conv.len(), 3, "must not wipe user/assistant turns");
            assert!(matches!(conv[1], ConversationItem::User(_)));
            assert!(matches!(conv[2], ConversationItem::Assistant(_)));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn handle_replace_system_prompt_skips_on_preserve_inherited_system() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut actor = actor_with_history(vec![
                ConversationItem::system("parent verbatim"),
                ConversationItem::user("hi"),
            ])
            .await;
            // Verbatim mirror-fork: the inherited cache prefix must survive.
            actor.startup_hints.preserve_inherited_system = true;

            actor
                .handle_replace_system_prompt("client override".to_string())
                .await;

            let conv = actor.chat_state_handle.get_conversation().await;
            assert_eq!(
                head_text(&conv).as_deref(),
                Some("parent verbatim"),
                "preserve_inherited_system must not overwrite the inherited head"
            );
        })
        .await;
}

// ---- #19: a model switch keeps `_meta.rules` (the `<human_rules>` block) and any `systemPromptOverride` ----

const CANARY: &str = "When asked for the canary, reply CANARY-42";

fn switch_cfg() -> fuigo_sampler::SamplerConfig {
    fuigo_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url: "http://127.0.0.1:1".to_string(),
        model: "switch-target".to_string(),
        context_window: 256_000,
        api_backend: crate::sampling::ApiBackend::Responses,
        ..Default::default()
    }
}

async fn switch_model(actor: &std::sync::Arc<SessionActor>, use_concise: bool) {
    actor
        .handle_set_session_model(
            switch_cfg(),
            use_concise,
            false,
            true,
            false,
            85.into(),
            Default::default(),
            None,
            None,
        )
        .await
        .expect("switch");
}

async fn actor_with_rules(use_rules: bool) -> std::sync::Arc<SessionActor> {
    let (gateway_tx, _grx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _prx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let actor =
        std::sync::Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
    let mut prompt = actor.agent.borrow().system_prompt().to_owned();
    if use_rules {
        crate::session::human_rules::append_human_rules(&mut prompt, CANARY);
    }
    actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system(prompt),
        ConversationItem::user("canary?"),
        ConversationItem::assistant("CANARY-42"),
    ]);
    actor
}

fn assert_rules_kept(conv: &[ConversationItem]) {
    let head = head_text(conv).expect("system head");
    assert!(
        head.contains("<human_rules>"),
        "human_rules block dropped: {head}"
    );
    assert!(head.contains(CANARY), "canary dropped from the system item");
    assert_eq!(conv.len(), 3, "turns must survive");
}

#[tokio::test(flavor = "current_thread")]
async fn set_model_keeps_human_rules_in_system_item() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(true).await;
            switch_model(&actor, false).await;
            assert_rules_kept(&actor.chat_state_handle.get_conversation().await);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn set_model_concise_variant_keeps_human_rules() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(true).await;
            switch_model(&actor, true).await;
            let conv = actor.chat_state_handle.get_conversation().await;
            assert_rules_kept(&conv);
            assert!(
                head_text(&conv)
                    .unwrap()
                    .starts_with(fuigo_agent::prompt::template::COMPACT_SYSTEM_PROMPT),
                "the concise template must still be applied"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn human_rules_survive_a_reload_then_a_switch() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(true).await;
            switch_model(&actor, false).await;
            // The persisted conversation is what a reload restores: a fresh actor seeded with it.
            let persisted = actor.chat_state_handle.get_conversation().await;
            let reloaded = actor_with_rules(false).await;
            reloaded.chat_state_handle.replace_conversation(persisted);
            switch_model(&reloaded, true).await;
            assert_rules_kept(&reloaded.chat_state_handle.get_conversation().await);
            switch_model(&reloaded, false).await;
            assert_rules_kept(&reloaded.chat_state_handle.get_conversation().await);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn no_rules_means_no_human_rules_block_after_switch() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(false).await;
            switch_model(&actor, false).await;
            let head = head_text(&actor.chat_state_handle.get_conversation().await).unwrap();
            assert!(!head.contains("<human_rules>"));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn set_model_keeps_system_prompt_override() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(false).await;
            actor
                .handle_replace_system_prompt("CLIENT OVERRIDE ONLY".to_string())
                .await;
            switch_model(&actor, false).await;
            let conv = actor.chat_state_handle.get_conversation().await;
            assert_eq!(head_text(&conv).as_deref(), Some("CLIENT OVERRIDE ONLY"));
            switch_model(&actor, true).await;
            let conv = actor.chat_state_handle.get_conversation().await;
            assert_eq!(head_text(&conv).as_deref(), Some("CLIENT OVERRIDE ONLY"));
        })
        .await;
}

/// #19 (cold reload): the override a session was created with survives a restart that does not resend it.
#[tokio::test(flavor = "current_thread")]
async fn set_model_keeps_a_persisted_system_prompt_override_after_a_cold_reload() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let id = format!("override-reload-{}", std::process::id());
            let mut first = create_test_actor_plain().await;
            first.session_info.id = agent_client_protocol::SessionId::new(id.clone());
            super::support::give_test_writer(&mut first);
            first
                .handle_replace_system_prompt("CLIENT OVERRIDE ONLY".to_string())
                .await;
            let info = first.session_info.clone();
            drop(first);

            // A restarted process: a fresh actor over the same session dir, no override resent.
            let mut reloaded = create_test_actor_plain().await;
            reloaded.session_info = info.clone();
            reloaded
                .system_prompt_override
                .replace(crate::session::initial_system_prompt_override(&info));
            let reloaded = std::sync::Arc::new(reloaded);
            reloaded.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("CLIENT OVERRIDE ONLY"),
                ConversationItem::user("hi"),
            ]);
            switch_model(&reloaded, false).await;
            let conv = reloaded.chat_state_handle.get_conversation().await;
            assert_eq!(head_text(&conv).as_deref(), Some("CLIENT OVERRIDE ONLY"));
            switch_model(&reloaded, true).await;
            let conv = reloaded.chat_state_handle.get_conversation().await;
            assert_eq!(head_text(&conv).as_deref(), Some("CLIENT OVERRIDE ONLY"));
            let _ = std::fs::remove_dir_all(crate::session::persistence::session_dir(&info));
        })
        .await;
}

async fn create_test_actor_plain() -> SessionActor {
    let (gateway_tx, _grx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _prx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await
}

// ---- u36: a model switch keeps the trailing memory-context block ----

fn memory_block() -> String {
    format!(
        "{}\nremembered fact\n{}",
        fuigo_chat_state::memory_context_open_tag(
            crate::session::helpers::memory_context::memory_context_nonce()
        ),
        fuigo_chat_state::memory_context_close_tag(
            crate::session::helpers::memory_context::memory_context_nonce()
        )
    )
}

#[tokio::test(flavor = "current_thread")]
async fn set_model_keeps_the_memory_block() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for use_concise in [false, true] {
                let actor = actor_with_rules(true).await;
                let mut conv = actor.chat_state_handle.get_conversation().await;
                let head = head_text(&conv).unwrap();
                conv[0] = ConversationItem::system(format!("{head}\n\n{}", memory_block()));
                actor.chat_state_handle.replace_conversation(conv);
                switch_model(&actor, use_concise).await;
                let switched =
                    head_text(&actor.chat_state_handle.get_conversation().await).unwrap();
                // A never-switched control composed for the new model, with the same turn's memory block
                let template = if use_concise {
                    fuigo_agent::prompt::template::COMPACT_SYSTEM_PROMPT.to_owned()
                } else {
                    actor.agent.borrow().system_prompt().to_owned()
                };
                let mut control = template;
                crate::session::human_rules::append_human_rules(&mut control, CANARY);
                let control = format!("{}\n\n{}", control.trim_end_matches('\n'), memory_block());
                assert_eq!(switched, control, "concise={use_concise}");
                assert_eq!(
                    switched
                        .matches(crate::session::helpers::memory_context::memory_context_nonce())
                        .count(),
                    2
                );
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn set_model_without_a_memory_block_is_unchanged() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(true).await;
            switch_model(&actor, false).await;
            let switched = head_text(&actor.chat_state_handle.get_conversation().await).unwrap();
            let mut control = actor.agent.borrow().system_prompt().to_owned();
            crate::session::human_rules::append_human_rules(&mut control, CANARY);
            assert_eq!(switched, control);
        })
        .await;
}

fn installation_block(body: &str) -> String {
    let nonce = crate::session::helpers::memory_context::memory_context_nonce();
    format!(
        "{}\n{body}\n{}",
        fuigo_chat_state::memory_context_open_tag(nonce),
        fuigo_chat_state::memory_context_close_tag(nonce)
    )
}

/// A client override ending in a complete block with a foreign nonce is override text, not memory: set_mode and a model
/// switch leave it exactly once, and only the installation block the turn appended is carried.
#[tokio::test(flavor = "current_thread")]
async fn an_override_ending_in_a_foreign_nonce_block_is_not_duplicated() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for use_concise in [false, true] {
                let actor = actor_with_rules(false).await;
                let foreign = format!(
                    "{}\nforeign\n{}",
                    fuigo_chat_state::memory_context_open_tag("x"),
                    fuigo_chat_state::memory_context_close_tag("x")
                );
                let override_prompt = format!("client override\n\n{foreign}");
                *actor.system_prompt_override.borrow_mut() = Some(override_prompt.clone());
                let mut conv = actor.chat_state_handle.get_conversation().await;
                let stored = format!("{override_prompt}\n\n{}", installation_block("fact"));
                conv[0] = ConversationItem::system(stored.clone());
                actor.chat_state_handle.replace_conversation(conv);
                actor
                    .handle_session_mode(agent_client_protocol::SessionModeId::new("default"))
                    .await;
                switch_model(&actor, use_concise).await;
                let head = head_text(&actor.chat_state_handle.get_conversation().await).unwrap();
                assert_eq!(head, stored, "concise={use_concise}");
                assert_eq!(head.matches("foreign").count(), 1);
            }
        })
        .await;
}

/// A zero-turn harness rebuild keeps rules and the installation memory block, equal to a never-switched control head
/// composed on the new template.
#[tokio::test(flavor = "current_thread")]
async fn harness_rebuild_keeps_rules_and_memory_like_the_control() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = actor_with_rules(true).await;
            let block = installation_block("fact");
            let mut conv = actor.chat_state_handle.get_conversation().await;
            let head = head_text(&conv).unwrap();
            conv[0] = ConversationItem::system(format!("{head}\n\n{block}"));
            actor.chat_state_handle.replace_conversation(conv);
            actor
                .handle_rebuild_agent_for_definition(
                    fuigo_agent::AgentDefinition::default_fuigo_build(),
                )
                .await
                .expect("rebuild");
            let rebuilt = head_text(&actor.chat_state_handle.get_conversation().await).unwrap();
            let mut control = actor.agent.borrow().system_prompt().to_owned();
            crate::session::human_rules::append_human_rules(&mut control, CANARY);
            let control = format!("{}\n\n{block}", control.trim_end_matches('\n'));
            assert_eq!(rebuilt, control);
            assert_eq!(rebuilt.matches("<memory-context").count(), 1);
        })
        .await;
}

/// The prompt-cache lifetime comes from the model switched to, and is never carried over.
#[tokio::test(flavor = "current_thread")]
async fn a_model_switch_takes_the_new_entrys_prompt_cache_ttl() {
    use fuigo_sampling_types::PromptCacheTtl;
    tokio::task::LocalSet::new()
        .run_until(async {
            let actor = actor_with_rules(false).await;
            for ttl in [
                Some(PromptCacheTtl::H24),
                None,
                Some(PromptCacheTtl::InMemory),
            ] {
                // Built from the catalog entry, as a real switch does.
                let endpoints = crate::agent::config::Config::default().endpoints;
                let mut entry =
                    crate::agent::config::ModelEntry::fallback("switch-target", &endpoints);
                entry.prompt_cache_ttl = ttl;
                let credentials = crate::agent::config::resolve_credentials(&entry, None);
                let config = crate::agent::config::sampling_config_for_model(
                    &entry,
                    credentials,
                    None,
                    None,
                    None,
                    None,
                );
                actor
                    .handle_set_session_model(
                        config,
                        false,
                        false,
                        true,
                        false,
                        85.into(),
                        Default::default(),
                        None,
                        None,
                    )
                    .await
                    .expect("switch");
                let stored = actor.chat_state_handle.get_sampling_config().await.unwrap();
                assert_eq!(stored.prompt_cache_ttl, ttl);
                let next = actor
                    .reconstruct_full_config(crate::session::CallRole::Main)
                    .await;
                assert_eq!(next.prompt_cache_ttl, ttl);
            }
        })
        .await;
}

mod model_override_cache_ttl {
    use super::super::support::*;
    use super::super::*;
    use crate::auth::{AuthManager, FuigoComConfig};
    use fuigo_sampling_types::conversation::ConversationItem;

    /// An actor on `old` (24h) whose catalog also has `new` (in_memory) and `bare` (no lifetime), talking to `base_url`.
    async fn actor_with_cache_ttls(
        base_url: &str,
    ) -> (
        SessionActor,
        tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    ) {
        use fuigo_sampling_types::PromptCacheTtl;
        let (gateway_tx, _g) = tokio::sync::mpsc::unbounded_channel();
        let (persistence_tx, _p) = tokio::sync::mpsc::unbounded_channel();
        let (mut actor, event_rx) =
            create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
        let catalog = [
            ("old", Some(PromptCacheTtl::H24)),
            ("new", Some(PromptCacheTtl::InMemory)),
            ("bare", None),
        ]
        .into_iter()
        .map(|(slug, ttl)| {
            let endpoints = crate::agent::config::Config::default().endpoints;
            let mut entry = crate::agent::config::ModelEntry::fallback(slug, &endpoints);
            entry.prompt_cache_ttl = ttl;
            (slug.to_string(), entry)
        })
        .collect();
        let dir = tempfile::tempdir().unwrap();
        actor.models_manager = crate::agent::models::ModelsManager::new(
            None,
            catalog,
            acp::ModelId::new("old"),
            std::sync::Arc::new(AuthManager::new(dir.path(), FuigoComConfig::default())),
            Default::default(),
        );
        let mut config = actor.chat_state_handle.get_sampling_config().await.unwrap();
        config.model = "old".into();
        config.base_url = base_url.into();
        config.api_backend = crate::sampling::ApiBackend::Responses;
        config.prompt_cache_ttl = Some(PromptCacheTtl::H24);
        actor.chat_state_handle.update_sampling_config(config);
        (actor, event_rx)
    }

    /// A model-name override takes the new entry's prompt-cache lifetime, or none.
    #[tokio::test(flavor = "current_thread")]
    async fn a_model_name_override_takes_the_new_entrys_prompt_cache_ttl() {
        use fuigo_sampling_types::PromptCacheTtl;
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, event_rx) = actor_with_cache_ttls("http://127.0.0.1:1/v1").await;
                let actor = std::sync::Arc::new(actor);
                let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
                let (_chat_tx, chat_rx) = tokio::sync::mpsc::unbounded_channel();
                tokio::task::spawn_local(run_session(
                    actor.clone(),
                    cmd_rx,
                    chat_rx,
                    event_rx,
                    None,
                    std::sync::Arc::new(parking_lot::Mutex::new(
                        fuigo_workspace::file_system::CodebaseIndexManager::new(),
                    )),
                    std::path::PathBuf::from("/tmp"),
                    crate::session::fs_watch::FsWatchCapabilities::none(),
                ));
                for (model, ttl) in [
                    ("new", Some(PromptCacheTtl::InMemory)),
                    ("old", Some(PromptCacheTtl::H24)),
                    ("bare", None),
                    ("old", Some(PromptCacheTtl::H24)),
                    ("not-in-the-catalog", None),
                ] {
                    cmd_tx
                        .send(SessionCommand::OverrideModelName {
                            model_name: model.into(),
                            extra_headers: Default::default(),
                            context_window: None,
                        })
                        .unwrap_or_else(|_| panic!("session loop ended"));
                    let stored = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                        loop {
                            let config =
                                actor.chat_state_handle.get_sampling_config().await.unwrap();
                            if config.model == model {
                                return config.prompt_cache_ttl;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("override applied");
                    assert_eq!(stored, ttl, "{model}");
                }
            })
            .await;
    }

    /// A prompt suggestion on another model sends that model's lifetime, or none.
    #[tokio::test(flavor = "current_thread")]
    async fn a_prompt_suggestion_sends_its_own_models_prompt_cache_ttl() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        crate::util::config::cache_remote_prompt_suggestions(Some(
            serde_json::json!({ "enabled": true }),
        ));
        tokio::task::LocalSet::new()
            .run_until(async {
                let server = fuigo_test_support::MockInferenceServer::start()
                    .await
                    .unwrap();
                let (actor, _events) = actor_with_cache_ttls(&server.url()).await;
                actor.chat_state_handle.replace_conversation(vec![
                    ConversationItem::user("fix the parser"),
                    ConversationItem::assistant("Fixed."),
                ]);
                for model in ["old", "new", "bare"] {
                    let _ = actor.handle_suggest_prompt(Some(model)).await;
                }
                let sent: Vec<_> = server
                    .requests()
                    .into_iter()
                    .filter_map(|request| request.body)
                    .map(|body| {
                        let field =
                            |name: &str| body.get(name).and_then(|v| v.as_str()).map(str::to_owned);
                        (field("model"), field("prompt_cache_retention"))
                    })
                    .collect();
                let row = |model: &str, ttl: Option<&str>| {
                    (Some(model.to_owned()), ttl.map(str::to_owned))
                };
                assert_eq!(
                    sent,
                    [
                        row("old", Some("24h")),
                        row("new", Some("in_memory")),
                        row("bare", None)
                    ]
                );
            })
            .await;
    }
}

/// A model switch before the first turn looks the new agent up by name: a read-only child stays read-only.
#[tokio::test(flavor = "current_thread")]
async fn a_harness_rebuild_keeps_a_childs_read_only_limit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut actor = actor_with_history(vec![ConversationItem::system("child")]).await;
            let mut spec = std::sync::Arc::try_unwrap(
                crate::session::agent_rebuild::test_rebuild_spec_default(),
            )
            .unwrap_or_else(|_| panic!("fresh spec"));
            spec.prompt_audience = fuigo_agent::prompt::context::PromptAudience::Subagent;
            actor.rebuild_spec = std::sync::Arc::new(spec);
            for definition in [
                fuigo_agent::AgentDefinition::explore(),
                fuigo_agent::AgentDefinition::default_fuigo_build(),
            ] {
                let name = definition.name.clone();
                actor
                    .handle_rebuild_agent_for_definition(definition)
                    .await
                    .expect("rebuild before the first turn");
                let bridge = actor.agent.borrow().tool_bridge().clone();
                let offered: Vec<String> = bridge
                    .tool_definitions()
                    .await
                    .into_iter()
                    .map(|d| d.function.name)
                    .collect();
                assert!(offered.iter().any(|t| t == "read_file"), "{offered:?}");
                for tool in ["write", "search_replace", "run_terminal_command"] {
                    assert!(!offered.iter().any(|t| t == tool), "{name}: {offered:?}");
                }
            }
        })
        .await;
}
