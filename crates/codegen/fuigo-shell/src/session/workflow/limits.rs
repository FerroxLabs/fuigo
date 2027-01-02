use super::super::tracker::{LimitPause, MAX_AUTO_RESUMES};
use super::*;
use crate::agent::models::ModelsManager;
use crate::session::acp_session::sampler_turn::{USER_TURNS, terminal_refusal};
use tokio::sync::Mutex;

#[derive(Clone)]
pub(super) struct LimitTimers {
    manager: std::sync::Weak<Mutex<WorkflowManager>>,
    models: ModelsManager,
    pub(super) shutdown: CancellationToken,
}

impl WorkflowManager {
    /// Called only after the restored session's refusal prompt is bound.
    pub(crate) async fn arm_limits(manager: &Arc<Mutex<Self>>, models: ModelsManager) {
        let timers = LimitTimers {
            manager: Arc::downgrade(manager),
            models,
            shutdown: CancellationToken::new(),
        };
        let mut manager = manager.lock().await;
        let states = manager.tracker.lock().snapshot();
        for state in states {
            let Some(pause) = &state.limit_pause else {
                continue;
            };
            let Some(reset) = pause.hit.reset_at else {
                continue;
            };
            let elapsed = chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(reset.timestamp_millis());
            if state.status == WorkflowRunStatus::BackOffPaused
                && elapsed > 0
                && elapsed as u64 > timers.window_ms()
            {
                manager.keep_paused(
                    &state.run_id,
                    pause,
                    "automatic resume window expired. Use /workflow resume.",
                );
                continue;
            }
            timers.arm(state);
        }
        manager.timers = Some(timers);
    }

    fn keep_paused(&self, id: &str, pause: &LimitPause, reason: &str) -> Option<u64> {
        let mut tracker = self.tracker.lock();
        let kind = match pause.hit.kind {
            crate::sampling::LimitKind::Usage => "usage limit",
            crate::sampling::LimitKind::Rate => "rate limit",
        };
        let state = tracker.pause_limit(id, pause.clone(), format!("paused: {kind}, {reason}"))?;
        self.notify.emit(&state, tracker.elapsed_ms(id), 0);
        Some(state.revision)
    }

    fn resume_limit(
        &mut self,
        state: WorkflowRunState,
        target: Option<String>,
    ) -> Result<(), LaunchError> {
        let id = state.run_id;
        let script = self
            .script_copy_for(&id)
            .ok_or_else(|| LaunchError::Store("missing script".into()))?;
        let resolved = super::super::registry::resolve_inline(script)
            .map_err(|e| LaunchError::Store(e.to_string()))?;
        let spec = LaunchSpec {
            objective: state.objective,
            args: self.args_copy_for(&id),
            agent_budget: state.agent_budget,
            effort: None,
            resume_run_id: Some(id),
            origin_prompt_id: None,
        };
        self.launch_with_failover(
            resolved,
            spec,
            state.limit_pause.map(|pause| (pause, target)),
        )?;
        Ok(())
    }
}

impl LimitTimers {
    fn window_ms(&self) -> u64 {
        self.models
            .limits()
            .max_auto_wait_hours
            .saturating_mul(3_600_000)
    }

    pub(super) fn can_wait(&self, pause: &LimitPause) -> bool {
        let max = self.window_ms();
        pause.hit.reset_at.is_some_and(|reset| {
            let wait = reset.timestamp_millis().saturating_sub(pause.paused_at_ms);
            wait > 0 && wait as u64 <= max
        })
    }

    pub(super) fn arm(&self, state: WorkflowRunState) {
        let Some(pause) = state
            .limit_pause
            .filter(|_| state.status == WorkflowRunStatus::BackOffPaused)
        else {
            return;
        };
        if pause.auto_resumes >= MAX_AUTO_RESUMES || pause.switch_refused {
            return;
        }
        let timers = self.clone();
        let id = state.run_id;
        let revision = state.revision;
        tokio::spawn(async move {
            tokio::select! {
                _ = timers.shutdown.cancelled()=>{},
                _ = timers.resume(id,revision,pause)=>{},
            }
        });
    }

    async fn resume(&self, id: String, mut revision: u64, pause: LimitPause) -> Option<()> {
        let target = if pause.tried_failover {
            None
        } else {
            self.models
                .failover_model(&pause.hit.model_id, &pause.hit.provider_id)
        };
        if target.is_none() {
            if !self.can_wait(&pause) {
                return None;
            }
            let delay = pause
                .hit
                .reset_at?
                .signed_duration_since(chrono::Utc::now())
                .to_std()
                .unwrap_or_default();
            tokio::time::sleep(delay).await;
        }
        let mut turns = USER_TURNS.subscribe();
        loop {
            let manager = self.manager.upgrade()?;
            let mut handle = manager.lock().await;
            let state = handle.tracker.lock().get(&id)?;
            if state.status != WorkflowRunStatus::BackOffPaused
                || state.revision != revision
                || self.shutdown.is_cancelled()
            {
                return None;
            }
            if terminal_refusal(&handle.session_id)
                || crate::session::quiesce::awaits_own_model(&handle.session_id)
            {
                if !state
                    .pause_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("user turn"))
                {
                    revision = handle.keep_paused(
                        &id,
                        &pause,
                        "waiting for a user turn in the parent session",
                    )?;
                }
                drop(handle);
                drop(manager);
                turns.changed().await.ok()?;
                continue;
            }
            if !crate::agent::folder_trust::project_scope_allowed(&handle.cwd) {
                return handle
                    .keep_paused(&id, &pause, "folder trust required. Use /workflow resume.")
                    .map(|_| ());
            }
            if let Some(model) = &target
                && self
                    .models
                    .failover_model(&pause.hit.model_id, &pause.hit.provider_id)
                    .as_ref()
                    != Some(model)
            {
                handle.keep_paused(&id, &pause, "failover model changed. Use /workflow resume.");
                return None;
            }
            if handle.resume_limit(state, target).is_err()
                && handle
                    .tracker
                    .lock()
                    .get(&id)
                    .is_some_and(|s| s.status == WorkflowRunStatus::BackOffPaused)
            {
                handle.keep_paused(
                    &id,
                    &pause,
                    "automatic resume unavailable. Use /workflow resume.",
                );
            }
            return Some(());
        }
    }
}
