//! The model id a switch saves for the session: the catalog key of the row in use, kept across effort changes.
use super::support::*;
use super::*;
use crate::agent::config::{EndpointsConfig, ModelEntry, ModelVariant};
use crate::session::{ContextWindowSwitch, SwitchContextWindow};
use fuigo_sampling_types::ReasoningEffort;
use std::sync::Arc;
use tokio::sync::mpsc;

const WIRE: &str = "gpt-6.2-astra";
const BASE_URL: &str = "http://127.0.0.1:1";

fn row(variant: Option<&str>) -> ModelEntry {
    let mut entry = ModelEntry::fallback(WIRE, &EndpointsConfig::default());
    entry.info.base_url = BASE_URL.to_owned();
    entry.info.supports_reasoning_effort = true;
    entry.info.api_backend = crate::sampling::ApiBackend::Responses;
    if let Some(id) = variant {
        entry.info.variants = vec![ModelVariant {
            effort: ReasoningEffort::High,
            model_id: id.to_owned(),
            context_window: None,
        }];
    }
    entry
}

fn target(model: &str) -> fuigo_sampler::SamplerConfig {
    fuigo_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url: BASE_URL.to_string(),
        model: model.to_string(),
        context_window: 100_000,
        api_backend: crate::sampling::ApiBackend::Responses,
        ..Default::default()
    }
}

fn plain_switch() -> ContextWindowSwitch {
    ContextWindowSwitch {
        selection: SwitchContextWindow::Preserve,
        supported: Vec::new(),
        auto: false,
        origin_auto: None,
    }
}

/// The model ids saved so far, oldest first.
fn saved_models(rx: &mut mpsc::UnboundedReceiver<PersistenceMsg>) -> Vec<String> {
    let mut saved = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let PersistenceMsg::CurrentModel {
            model_id: Some(id), ..
        } = msg
        {
            saved.push(id.0.to_string());
        }
    }
    saved
}

#[tokio::test(flavor = "current_thread")]
async fn a_switch_saves_the_chosen_key_and_an_effort_change_leaves_it() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(1_000, 100_000, 85, gateway_tx, persistence_tx).await);
            for key in [
                "chatgpt/gpt-6.2-astra",
                "openai-key/gpt-6.2-astra",
                "openai-key-b/gpt-6.2-astra",
            ] {
                actor.models_manager.insert_test_entry(key, row(None));
            }

            let mut first = target(WIRE);
            first.api_key = Some("first-account".into());
            actor
                .handle_set_session_model(
                    first,
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    plain_switch(),
                    Some("openai-key/gpt-6.2-astra".to_owned()),
                    None,
                )
                .await
                .unwrap();
            let _ = saved_models(&mut persistence_rx);
            *actor.turn_summary_task.borrow_mut() =
                Some(tokio::task::spawn_local(std::future::pending::<()>()));
            actor
                .handle_set_session_model(
                    target(WIRE),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    plain_switch(),
                    Some("openai-key-b/gpt-6.2-astra".to_owned()),
                    None,
                )
                .await
                .expect("switch");
            assert!(
                actor.turn_summary_task.borrow().is_none(),
                "a deferred summary cannot follow the switch"
            );
            assert_eq!(
                saved_models(&mut persistence_rx),
                ["openai-key-b/gpt-6.2-astra"]
            );

            actor
                .handle_set_reasoning_effort(
                    ReasoningEffort::Medium,
                    false,
                    "openai-key-b/gpt-6.2-astra".to_owned(),
                )
                .await
                .expect("effort");
            assert!(
                saved_models(&mut persistence_rx).is_empty(),
                "an effort change that keeps the model must not replace the saved key"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn unpark_cannot_send_a_hidden_answer_to_a_new_endpoint() {
    use crate::session::post_turn_display::{DisplayClients, PostTurnGate};
    use crate::session::quiesce::{self, ParkMode, ParkOp};

    tokio::task::LocalSet::new()
        .run_until(async {
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .unwrap();
            for release_queued in [false, true] {
                let (gateway_tx, _rx) = mpsc::unbounded_channel();
                let (persistence_tx, _prx) = mpsc::unbounded_channel();
                let mut actor = create_test_actor(0, 100_000, 85, gateway_tx, persistence_tx).await;
                actor.turn_summary_enabled = PostTurnGate::WhenDisplayed;
                let actor = Arc::new(actor);
                let sid = actor.session_id_string();
                let mut clients = DisplayClients::default();
                clients.initialized(None, true, true);
                clients.attached(None, &sid);
                actor.chat_state_handle.replace_conversation(vec![
                    ConversationItem::user("check the parser"),
                    ConversationItem::assistant("done"),
                ]);
                actor.restart_turn_summary("original".into());
                let op = quiesce::begin_park(&sid, ParkMode::Hold).unwrap();
                let park = ParkOp {
                    session: sid.as_str().into(),
                    op,
                };
                let report = actor.quiesce_probe(&park, false).await;
                assert!(report.turn_summary_deferred);
                assert!(quiesce::complete_park(&sid, op));
                let queued = release_queued.then(|| quiesce::unpark(&sid).unwrap());

                let mut next = target("test");
                next.base_url = server.url();
                actor
                    .handle_set_session_model(
                        next,
                        false,
                        false,
                        false,
                        true,
                        85.into(),
                        plain_switch(),
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                let entry = queued.unwrap_or_else(|| quiesce::unpark(&sid).unwrap());
                actor.quiesce_release(entry.owed, false);
                clients.summary_views(None, [sid.clone()].into());
                let task = actor.turn_summary_task.borrow_mut().take();
                if let Some(task) = task {
                    task.await.unwrap();
                }
                clients.session_ended(&sid);
                assert!(
                    server.requests().is_empty(),
                    "the old answer reached the new endpoint"
                );
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_effort_change_back_from_a_variant_saves_the_row_in_use() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(1_000, 100_000, 85, gateway_tx, persistence_tx).await);
            // Two rows send the same id from the same endpoint and both route High to a variant of their own.
            actor
                .models_manager
                .insert_test_entry("a/gpt-6.2-astra", row(Some("gpt-6.2-astra-high-a")));
            actor
                .models_manager
                .insert_test_entry("b/gpt-6.2-astra", row(Some("gpt-6.2-astra-high-b")));

            actor
                .handle_set_session_model(
                    target(WIRE),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    plain_switch(),
                    Some("a/gpt-6.2-astra".to_owned()),
                    None,
                )
                .await
                .expect("switch");
            let _ = saved_models(&mut persistence_rx);

            *actor.turn_summary_task.borrow_mut() =
                Some(tokio::task::spawn_local(std::future::pending::<()>()));
            actor
                .handle_set_reasoning_effort(
                    ReasoningEffort::High,
                    false,
                    "a/gpt-6.2-astra".to_owned(),
                )
                .await
                .expect("high");
            assert!(actor.turn_summary_task.borrow().is_none());
            assert_eq!(saved_models(&mut persistence_rx), ["gpt-6.2-astra-high-a"]);

            actor
                .handle_set_reasoning_effort(
                    ReasoningEffort::Low,
                    false,
                    "a/gpt-6.2-astra".to_owned(),
                )
                .await
                .expect("low");
            assert_eq!(
                saved_models(&mut persistence_rx),
                ["a/gpt-6.2-astra"],
                "back on the base id, the row the session was switched to"
            );
        })
        .await;
}
