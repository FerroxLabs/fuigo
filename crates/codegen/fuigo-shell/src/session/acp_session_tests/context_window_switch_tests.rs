//! `/context-window`: how a model switch resolves, applies, persists and forgets the session's window selection.
use super::support::*;
use super::*;
use crate::session::{ContextWindowSwitch, SwitchContextWindow};
use std::num::NonZeroU64;
use std::sync::Arc;
use tokio::sync::mpsc;

fn w(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

fn target(model: &str, default_window: u64) -> fuigo_sampler::SamplerConfig {
    fuigo_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url: "http://127.0.0.1:1".to_string(),
        model: model.to_string(),
        context_window: default_window,
        api_backend: crate::sampling::ApiBackend::Responses,
        ..Default::default()
    }
}

fn switch(selection: SwitchContextWindow, supported: &[u64]) -> ContextWindowSwitch {
    ContextWindowSwitch {
        selection,
        supported: supported.iter().copied().map(w).collect(),
        auto: false,
        origin_auto: None,
    }
}

async fn window_of(actor: &Arc<SessionActor>) -> u64 {
    actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("sampling config")
        .context_window
        .get()
}

fn selection_of(actor: &Arc<SessionActor>) -> Option<NonZeroU64> {
    crate::session::handle::load_context_window_selection(
        &actor.compaction.context_window_selection,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn selection_applies_to_the_sampling_config_and_is_persisted() {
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

            actor
                .handle_set_session_model(
                    target("m", 100_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(
                        SwitchContextWindow::Set(Some(w(400_000))),
                        &[100_000, 400_000],
                    ),
                    None,
                    None,
                )
                .await
                .expect("switch");
            assert_eq!(window_of(&actor).await, 400_000);
            assert_eq!(selection_of(&actor), Some(w(400_000)));

            let mut persisted = None;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::CurrentModel { context_window, .. } = msg {
                    persisted = Some(context_window);
                }
            }
            assert_eq!(persisted, Some(Some(Some(w(400_000)))));
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_window_the_model_does_not_list_is_refused_and_forgotten() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(1_000, 100_000, 85, gateway_tx, persistence_tx).await);

            actor
                .handle_set_session_model(
                    target("m", 100_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(
                        SwitchContextWindow::Set(Some(w(400_000))),
                        &[100_000, 400_000],
                    ),
                    None,
                    None,
                )
                .await
                .expect("switch");
            assert_eq!(selection_of(&actor), Some(w(400_000)));

            // An explicit selection the new model does not list is dropped; the model default applies
            actor
                .handle_set_session_model(
                    target("m", 100_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(
                        SwitchContextWindow::Set(Some(w(900_000))),
                        &[100_000, 400_000],
                    ),
                    None,
                    None,
                )
                .await
                .expect("switch");
            assert_eq!(selection_of(&actor), None);
            assert_eq!(window_of(&actor).await, 100_000);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_plain_switch_carries_the_selection_only_while_the_new_model_lists_it() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(1_000, 100_000, 85, gateway_tx, persistence_tx).await);

            actor
                .handle_set_session_model(
                    target("a", 100_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(
                        SwitchContextWindow::Set(Some(w(400_000))),
                        &[100_000, 400_000],
                    ),
                    None,
                    None,
                )
                .await
                .expect("switch");

            // Another model that lists 400k too: carried
            actor
                .handle_set_session_model(
                    target("b", 200_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(SwitchContextWindow::Preserve, &[200_000, 400_000]),
                    None,
                    None,
                )
                .await
                .expect("switch");
            assert_eq!(window_of(&actor).await, 400_000);

            // A model that does not list it: its own default, the selection stays remembered for models that do
            actor
                .handle_set_session_model(
                    target("c", 128_000),
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    switch(SwitchContextWindow::Preserve, &[128_000]),
                    None,
                    None,
                )
                .await
                .expect("switch");
            assert_eq!(window_of(&actor).await, 128_000);
        })
        .await;
}

/// The window drives the compaction threshold: the percentage applies to the selected window, not the default.
#[tokio::test(flavor = "current_thread")]
async fn selected_window_is_the_compaction_basis_and_survives_server_overflow_rules() {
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
            actor
                .handle_set_session_model(
                    target("m", 100_000),
                    false,
                    false,
                    false,
                    true,
                    80.into(),
                    switch(
                        SwitchContextWindow::Set(Some(w(400_000))),
                        &[100_000, 400_000],
                    ),
                    None,
                    None,
                )
                .await
                .expect("switch");
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(
                cfg.context_window.get() * u64::from(actor.compaction.threshold_percent.get())
                    / 100,
                320_000
            );

            // The window the server reports is ignored while the selection is in use
            assert!(actor.is_context_window_fixed(cfg.context_window));
            // A server window at or above the selection keeps it
            assert_eq!(
                actor.context_window_after_overflow(&cfg, w(500_000)),
                w(400_000)
            );
            // A server window below the selection wins and the selection is cleared and persisted as cleared
            assert_eq!(
                actor.context_window_after_overflow(&cfg, w(200_000)),
                w(200_000)
            );
            assert_eq!(selection_of(&actor), None);
            let mut cleared = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::CurrentModel {
                    context_window: Some(None),
                    ..
                } = msg
                {
                    cleared = true;
                }
            }
            assert!(cleared);
        })
        .await;
}

async fn switch_threshold(
    actor: &Arc<SessionActor>,
    selection: SwitchContextWindow,
    model: Option<&crate::agent::config::ModelInfo>,
) -> (u64, u8) {
    let threshold = crate::util::config::resolve_auto_compact_threshold(
        &crate::agent::config::Config::default(),
        "wide",
        model,
    );
    let window = model.map_or(1_000_000, |info| info.context_window.get());
    actor
        .handle_set_session_model(
            target("wide", window),
            false,
            false,
            false,
            true,
            threshold,
            switch(selection, &[256_000, 1_000_000, 2_000_000]),
            None,
            None,
        )
        .await
        .unwrap();
    let info = actor.build_session_info().await.context;
    (info.total, info.auto_compact_threshold_percent)
}

async fn with_threshold_test(test: impl std::future::Future<Output = ()>) {
    if !fuigo_test_support::env::rerun_in_own_process() {
        let _home = fuigo_test_support::FuigoHome::new();
        let _percent = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
        let _cap = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_MAX_TOKENS");
        tokio::task::LocalSet::new().run_until(test).await;
    }
}

async fn threshold_actor(total_tokens: u64, window: u64) -> SessionActor {
    let (gateway, _) = mpsc::unbounded_channel();
    let (persistence, _) = mpsc::unbounded_channel();
    create_test_actor(total_tokens, window, 85, gateway, persistence).await
}

#[tokio::test(flavor = "current_thread")]
async fn restored_automatic_switch_caps_the_session_override() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut actor = threshold_actor(1_000, 1_000_000).await;
            actor.compaction.context_window_override = Some(w(1_000_000));
            let actor = Arc::new(actor);
            let sampling = target("flux-fast", 1_000_000);
            let limit = crate::agent::config::window_for_pair(
                &sampling.model,
                &sampling.base_url,
                Some(w(1_000_000)),
            )
            .0
            .get();
            assert!(limit < 1_000_000);
            let mut restore = switch(SwitchContextWindow::Set(Some(w(1_000_000))), &[1_000_000]);
            restore.origin_auto = Some(true);
            actor
                .handle_set_session_model(
                    sampling,
                    false,
                    false,
                    false,
                    true,
                    85.into(),
                    restore,
                    None,
                    None,
                )
                .await
                .expect("restore the automatic switch");
            assert_eq!(window_of(&actor).await, limit);
            assert_eq!(selection_of(&actor), Some(w(1_000_000)));
        })
        .await;
}

#[tokio::test]
async fn cap_uses_the_actor_window_after_selection_and_override() {
    with_threshold_test(async {
        for (window_override, expected) in
            [(None, (256_000, 85)), (Some(w(2_000_000)), (2_000_000, 20))]
        {
            let mut actor = threshold_actor(1_000, 100_000).await;
            actor.compaction.context_window_override = window_override;
            let selection = SwitchContextWindow::Set(Some(w(256_000)));
            let current = switch_threshold(&Arc::new(actor), selection, None).await;
            assert_eq!(current, expected);
        }
    })
    .await;
}

#[tokio::test]
async fn cap_applies_on_restore_with_saved_window() {
    with_threshold_test(async {
        let actor = Arc::new(threshold_actor(1_000, 100_000).await);
        actor
            .compaction
            .context_window_selection
            .store(2_000_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            switch_threshold(&actor, SwitchContextWindow::Preserve, None).await,
            (2_000_000, 20)
        );
        let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
        cfg.context_window = w(500_000);
        actor.chat_state_handle.update_sampling_config(cfg);
        let info = actor.build_session_info().await.context;
        assert_eq!(
            (info.total, info.auto_compact_threshold_percent),
            (500_000, 80)
        );
    })
    .await;
}

#[tokio::test]
async fn r368_headless_switch_keeps_the_catalog_percentage() {
    with_threshold_test(async {
        let mut actor = threshold_actor(600_000, 256_000).await;
        actor.startup_hints.non_interactive = true;
        let actor = Arc::new(actor);
        let mut model = crate::agent::config::ModelInfo::fallback("wide");
        model.context_window = w(256_000);
        let selection = SwitchContextWindow::Set(Some(w(1_000_000)));
        let current = switch_threshold(&actor, selection, Some(&model)).await;
        assert_eq!(current, (1_000_000, 85));
        assert!(actor.check_auto_compact_needed().await.is_none());
    })
    .await;
}

#[tokio::test]
async fn r368_trigger_and_prefire_use_consistent_switch_settings() {
    with_threshold_test(async {
        let actor = threshold_actor(60_000, 256_000).await;
        let mut next = actor.chat_state_handle.get_sampling_config().await.unwrap();
        next.context_window = w(2_000_000);
        let threshold = crate::util::config::resolve_auto_compact_threshold(
            &crate::agent::config::Config::default(),
            "test",
            None,
        );
        actor.set_compaction_threshold(256_000, threshold.clone());
        let (trigger, prefire, ()) = tokio::join!(
            biased;
            actor.check_auto_compact_needed(),
            actor.should_prefire_two_pass(),
            async {
                // The preceding futures have queued their first reads. Publish the switch before their next reads.
                actor.set_compaction_threshold(next.context_window.get(), threshold);
                actor.chat_state_handle.update_sampling_config(next);
            },
        );
        assert_eq!((trigger.is_some(), prefire), (false, false));
        assert_eq!(
            actor
                .build_session_info()
                .await
                .context
                .auto_compact_threshold_percent,
            20
        );
    })
    .await;
}
