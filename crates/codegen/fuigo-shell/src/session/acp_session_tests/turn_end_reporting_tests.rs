//! The turn-end hooks, driven through the real cancel and dispatch paths.

use super::support::*;
use super::turn_end_hooks::ReportOutcome;
use super::turn_end_hooks::TurnEnd;
use super::turn_report_slot::{CommitOutcome, TurnReportState};
use super::*;
use crate::session::CancelTrigger;
use fuigo_hooks::event::{HookEventName, StopCancelledReason, StopFailureKind};

#[derive(Default)]
pub(super) struct RecordingLifecycle {
    pub(super) aborts: std::cell::Cell<usize>,
    idles: std::cell::Cell<usize>,
}

#[async_trait::async_trait(?Send)]
impl fuigo_agent_lifecycle::LocalTurnLifecycleContributor for RecordingLifecycle {
    async fn on_turn_abort(&self, _input: &fuigo_agent_lifecycle::TurnAbortInput) {
        self.aborts.set(self.aborts.get() + 1);
    }
}

#[async_trait::async_trait(?Send)]
impl fuigo_agent_lifecycle::LocalSessionLifecycleContributor for RecordingLifecycle {
    async fn on_session_idle(&self, _input: &fuigo_agent_lifecycle::SessionIdleInput) {
        self.idles.set(self.idles.get() + 1);
    }
}

struct Harness {
    actor: Arc<SessionActor>,
    lifecycle: std::rc::Rc<RecordingLifecycle>,
    gateway: Option<tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>>,
    events: Option<tokio::sync::mpsc::UnboundedReceiver<SessionEvent>>,
    /// Stands in for the one `run_session` owns; [`Self::spawn_loop`] retires it.
    queue: Option<super::turn_end_hooks::TurnEndQueue>,
    /// Held only so the loop does not see its chat channel close.
    chat: Option<tokio::sync::mpsc::UnboundedSender<fuigo_chat_state::ChatStateEvent>>,
    hook_workspace: Option<tempfile::TempDir>,
}

impl Harness {
    async fn new() -> Self {
        Self::build(false, None, None).await
    }

    async fn subagent() -> Self {
        Self::build(true, None, None).await
    }

    async fn with_hook_workspace() -> Self {
        Self::build(
            false,
            Some(tempfile::TempDir::new().expect("hook cwd")),
            None,
        )
        .await
    }

    /// A hook workspace plus a session process scope, as a resident session has.
    async fn with_hook_workspace_and_scope(scope: fuigo_tools::util::ProcessScope) -> Self {
        Self::build(
            false,
            Some(tempfile::TempDir::new().expect("hook cwd")),
            Some(scope),
        )
        .await
    }

    async fn build(
        is_subagent: bool,
        hook_workspace: Option<tempfile::TempDir>,
        scope: Option<fuigo_tools::util::ProcessScope>,
    ) -> Self {
        let (gateway_tx, gateway) = tokio::sync::mpsc::unbounded_channel();
        let (persistence_tx, mut persistence) =
            tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
        // Drop each message rather than hold the queue: that drops any ack channel inside it
        // A writer waiting on one then fails fast instead of waiting forever
        tokio::task::spawn_local(async move { while persistence.recv().await.is_some() {} });
        let (mut actor, events) =
            create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
        if let Some(dir) = hook_workspace.as_ref() {
            actor.hook_resolved_workspace_root = dir.path().to_string_lossy().into_owned();
        }
        if scope.is_some() {
            actor.tool_context.process_scope = scope;
        }
        actor.startup_hints.is_subagent = is_subagent;
        if is_subagent {
            actor.startup_hints.subagent_type = Some("explore".into());
        }
        let lifecycle = std::rc::Rc::new(RecordingLifecycle::default());
        let mut builder = fuigo_agent_lifecycle::LocalExtensionRegistryBuilder::default();
        builder.turn_lifecycle_contributor(lifecycle.clone());
        builder.session_lifecycle_contributor(lifecycle.clone());
        actor.extension_registry = builder.build();
        let actor = Arc::new(actor);
        Self {
            queue: Some(super::turn_end_hooks::TurnEndQueue::spawn(actor.clone())),
            actor,
            lifecycle,
            gateway: Some(gateway),
            events: Some(events),
            chat: None,
            hook_workspace,
        }
    }

    /// Drains without respawning the queue, leaving the next report nowhere to go.
    async fn close_turn_end_queue(&mut self) {
        if let Some(queue) = self.queue.take() {
            queue.drain().await;
        }
    }

    /// Runs every queued report, then respawns the queue, so a test never races the worker.
    async fn drain_turn_ends(&mut self) {
        if let Some(queue) = self.queue.take() {
            queue.drain().await;
        }
        self.queue = Some(super::turn_end_hooks::TurnEndQueue::spawn(
            self.actor.clone(),
        ));
    }

    /// Drives the real `run_session`.
    /// Takes the gateway, whose notifications must be acknowledged or the actor blocks; hook events land in the returned buffer.
    async fn spawn_loop(
        &mut self,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<SessionCommand>,
        std::rc::Rc<std::cell::RefCell<Vec<serde_json::Value>>>,
    ) {
        if let Some(queue) = self.queue.take() {
            queue.drain().await;
        }
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chat_tx, chat_rx) = tokio::sync::mpsc::unbounded_channel();
        self.chat = Some(chat_tx);
        let events = self.events.take().expect("one loop per harness");
        let fired = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = fired.clone();
        let mut gateway = self.gateway.take().expect("the loop owns the gateway");
        tokio::task::spawn_local(async move {
            while let Some(msg) = gateway.recv().await {
                match msg {
                    fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                        if args.request.method.as_ref() == "fuigo/hooks/event" {
                            sink.borrow_mut()
                                .push(serde_json::from_str(args.request.params.get()).unwrap());
                        }
                    }
                    fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                        let _ = args.response_tx.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        tokio::task::spawn_local(super::run_session(
            self.actor.clone(),
            cmd_rx,
            chat_rx,
            events,
            None,
            Arc::new(parking_lot::Mutex::new(
                fuigo_workspace::file_system::CodebaseIndexManager::new(),
            )),
            std::path::PathBuf::from("/tmp"),
            crate::session::fs_watch::FsWatchCapabilities::none(),
        ));
        (cmd_tx, fired)
    }

    fn listen(&self, events: &[HookEventName]) {
        let mut hooks = crate::extensions::hooks::ClientHooks::new();
        for event in events {
            hooks.insert(
                *event,
                vec![crate::extensions::hooks::ClientHookGroup {
                    matcher: None,
                    callback_ids: vec!["cb".to_string()],
                    timeout: None,
                }],
            );
        }
        *self.actor.client_hooks.borrow_mut() = hooks;
    }

    /// A running turn whose prompt is queued at the front, which is what makes a completion this actor's own.
    async fn queue_turn(
        &self,
        prompt_id: &str,
    ) -> tokio::sync::oneshot::Receiver<PromptTurnResult> {
        let (item, rx) = super::turn_completion_emit_tests::pending_input(prompt_id);
        let handle = tokio::task::spawn_local(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        })
        .abort_handle();
        self.run_turn(prompt_id, item, handle).await;
        rx
    }

    async fn start_turn(&self, prompt_id: &str) {
        let handle = tokio::task::spawn_local(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        })
        .abort_handle();
        self.run_turn(prompt_id, user_item(prompt_id, "test"), handle)
            .await;
    }

    async fn run_turn(&self, prompt_id: &str, item: InputItem, handle: tokio::task::AbortHandle) {
        *self
            .actor
            .current_prompt_id
            .lock()
            .expect("current_prompt_id mutex poisoned") = Some(prompt_id.to_string());
        let mut state = self.actor.state.lock().await;
        state.running_task = Some(AgentTask::new_at_epoch(
            prompt_id,
            self.actor.turn_report.epoch(),
            handle,
        ));
        state.pending_inputs.push_back(item);
    }

    async fn cancel(&self, trigger: CancelTrigger) -> super::cancel::CancelOutcome {
        self.cancel_with(trigger, true).await
    }

    async fn cancel_with(
        &self,
        trigger: CancelTrigger,
        cancel_subagents: bool,
    ) -> super::cancel::CancelOutcome {
        self.actor
            .cancel_running_task(crate::session::CancelOptions {
                cancel_subagents,
                trigger: Some(trigger),
                user_initiated: true,
                ..Default::default()
            })
            .await
    }

    fn fired(&mut self) -> Vec<String> {
        self.fired_payloads()
            .iter()
            .filter_map(|p| p["hookEventName"].as_str().map(str::to_string))
            .collect()
    }

    fn fired_payloads(&mut self) -> Vec<serde_json::Value> {
        let gateway = self
            .gateway
            .as_mut()
            .expect("the loop owns the gateway; assert on the sink it returns");
        let mut events = Vec::new();
        while let Ok(msg) = gateway.try_recv() {
            if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg
                && args.request.method.as_ref() == "fuigo/hooks/event"
            {
                events.push(serde_json::from_str(args.request.params.get()).unwrap());
            }
        }
        events
    }
}

async fn run(test: impl std::future::Future<Output = ()>) {
    tokio::task::LocalSet::new().run_until(test).await;
}

#[tokio::test(flavor = "current_thread")]
async fn interrupting_a_turn_reports_stop_cancelled_once() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled, HookEventName::StopFailure]);
        h.actor
            .chat_state_handle
            .push_assistant_response(ConversationItem::assistant("partway through"));
        h.start_turn("p1").await;

        let outcome = h.cancel(CancelTrigger::CtrlC).await;
        assert!(outcome.turn_stopped);
        h.drain_turn_ends().await;
        let fired = h.fired_payloads();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0]["hookEventName"], "stop_cancelled");
        assert_eq!(fired[0]["reason"], "user_interrupt");
        assert_eq!(fired[0]["cancelTrigger"], "ctrl_c");
        assert_eq!(fired[0]["lastAssistantMessage"], "partway through");

        let second = h.actor.claim_and_queue(
            "p1",
            h.actor.turn_report.epoch(),
            TurnEnd::Failed {
                error: StopFailureKind::Unknown,
                error_details: None,
                last_assistant_message: None,
            },
        );
        assert_eq!(
            second,
            ReportOutcome::AlreadyReported,
            "the turn's one report is used up"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn interrupting_a_parked_stop_gate_still_reports() {
    for cancel_subagents in [true, false] {
        run(async move {
            let mut h = Harness::new().await;
            h.listen(&[HookEventName::Stop, HookEventName::StopCancelled]);

            let actor = h.actor.clone();
            let gate = tokio::task::spawn_local(async move { actor.run_stop_gate("p1", 0).await });
            h.run_turn("p1", user_item("p1", "test"), gate.abort_handle())
                .await;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !matches!(h.actor.turn_report.state(), TurnReportState::Held { .. }) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the gate must reach its claim");
            assert!(!gate.is_finished());

            let _ = h.cancel_with(CancelTrigger::CtrlC, cancel_subagents).await;
            h.drain_turn_ends().await;
            assert_eq!(h.fired(), ["stop_cancelled"], "{cancel_subagents}");
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_cancel_after_a_committed_gate_reports_nothing() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;
        let claim = h
            .actor
            .turn_report
            .claim_for_gate()
            .expect("the gate claims");
        assert_eq!(claim.commit(), CommitOutcome::Reported, "the gate commits");

        let _ = h.cancel(CancelTrigger::CtrlC).await;
        h.drain_turn_ends().await;
        assert!(h.fired_payloads().is_empty(), "the turn already reported");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn interrupting_the_turn_after_a_reported_one_still_reports() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;

        let _ = h.cancel(CancelTrigger::CtrlC).await;
        h.drain_turn_ends().await;
        assert_eq!(h.fired(), ["stop_cancelled"]);

        {
            let mut state = h.actor.state.lock().await;
            state.pending_inputs.push_back(user_item("p2", "alice"));
        }
        let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
        h.actor
            .clone()
            .maybe_start_running_task(completion_tx)
            .await;

        let _ = h.cancel(CancelTrigger::CtrlC).await;
        h.drain_turn_ends().await;
        assert_eq!(
            h.fired(),
            ["stop_cancelled"],
            "a turn interrupted before its first poll still reports"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_late_report_cannot_spend_the_next_turns_slot() {
    run(async {
        let h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);

        let epoch = h.actor.turn_report.epoch();
        h.actor.turn_report.start_next_turn();

        let late = h.actor.claim_and_queue(
            "p1",
            epoch,
            TurnEnd::Cancelled {
                reason: StopCancelledReason::UserInterrupt,
                trigger: None,
                reason_details: None,
                last_assistant_message: None,
            },
        );
        assert_eq!(late, ReportOutcome::AlreadyReported);
        assert_eq!(h.actor.turn_report.state(), TurnReportState::Free);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_rewind_reports_nothing_but_still_settles_the_session() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        {
            let mut state = h.actor.state.lock().await;
            state.rewindable = true;
        }
        h.start_turn("p1").await;

        let outcome = h
            .actor
            .cancel_running_task(crate::session::CancelOptions {
                history: crate::session::CancelHistoryDisposition::RewindIfNoOutput {
                    prompt_id: None,
                },
                trigger: Some(CancelTrigger::Esc),
                user_initiated: true,
                ..Default::default()
            })
            .await;
        assert!(outcome.turn_stopped);
        assert_eq!(h.lifecycle.aborts.get(), 1);
        h.drain_turn_ends().await;
        assert!(h.fired_payloads().is_empty(), "a rewind ends no turn");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_announces_its_abort_once() {
    run(async {
        let h = Harness::new().await;
        let interrupted = fuigo_agent_lifecycle::TurnAbortReason::Interrupted;
        let first = h.actor.turn_report.epoch();
        h.actor.notify_turn_abort(first, interrupted).await;
        h.actor.notify_turn_abort(first, interrupted).await;
        assert_eq!(h.lifecycle.aborts.get(), 1);

        h.actor.turn_report.start_next_turn();
        let second = h.actor.turn_report.epoch();
        h.actor.notify_turn_abort(first, interrupted).await;
        assert_eq!(h.lifecycle.aborts.get(), 1, "the old turn does not repeat");
        h.actor.notify_turn_abort(second, interrupted).await;
        assert_eq!(
            h.lifecycle.aborts.get(),
            2,
            "the new turn announces its own"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_subagent_session_end_names_the_child() {
    run(async {
        let events = [HookEventName::SessionEnd, HookEventName::Stop];

        let mut parent = Harness::new().await;
        parent.listen(&events);
        let timer = fuigo_telemetry::session_end::SessionEndTimer::new_shared();
        super::run_loop::fire_session_end_hooks(
            &parent.actor,
            "shutdown",
            &timer,
            &mut super::run_loop::DeferredStart::new(),
        )
        .await;
        assert_eq!(parent.fired(), vec!["session_end", "stop"]);

        let mut child = Harness::subagent().await;
        child.listen(&events);
        let child_timer = fuigo_telemetry::session_end::SessionEndTimer::new_shared();
        super::run_loop::fire_session_end_hooks(
            &child.actor,
            "shutdown",
            &child_timer,
            &mut super::run_loop::DeferredStart::new(),
        )
        .await;
        let fired = child.fired_payloads();
        assert_eq!(
            fired.len(),
            1,
            "the session-end `Stop` stays subagent-guarded"
        );
        assert_eq!(fired[0]["hookEventName"], "session_end");
        assert_eq!(fired[0]["subagentType"], "explore");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_hook_on_another_event_leaves_the_slot_free() {
    run(async {
        let h = Harness::new().await;
        h.listen(&[HookEventName::PreToolUse]);
        // A file registry too, so only the per-event check holds the slot back.
        *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
            super::client_hooks_tests::file_registry_with_spec(HookEventName::PreToolUse, "true"),
        ));
        h.start_turn("p1").await;

        let _ = h.cancel(CancelTrigger::CtrlC).await;
        assert_eq!(h.actor.turn_report.state(), TurnReportState::Free);
        assert_eq!(
            h.actor.report_turn_end(
                "p1",
                TurnEnd::Failed {
                    error: StopFailureKind::Unknown,
                    error_details: None,
                    last_assistant_message: None,
                },
            ),
            ReportOutcome::NoListener
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn only_a_settled_main_session_offers_an_idle_ping() {
    run(async {
        let parent = Harness::new().await;
        parent.start_turn("p1").await;
        parent.actor.emit_session_idle_if_idle().await;
        assert_eq!(
            parent.lifecycle.idles.get(),
            0,
            "a running turn is not idle"
        );

        {
            let mut state = parent.actor.state.lock().await;
            state.pending_inputs.clear();
            state.running_task = None;
            // Suppressed by the interrupt that ended the turn, which must not swallow the ping.
            state.notifications_suppressed = true;
        }
        parent.actor.emit_session_idle_if_idle().await;
        assert_eq!(parent.lifecycle.idles.get(), 1);

        let child = Harness::subagent().await;
        child.actor.emit_session_idle_if_idle().await;
        assert_eq!(child.lifecycle.idles.get(), 0);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_subagent_reports_only_its_own_turn_ends() {
    run(async {
        let mut h = Harness::subagent().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;
        let epoch = h.actor.turn_report.epoch();
        let end = |reason| TurnEnd::Cancelled {
            reason,
            trigger: None,
            reason_details: None,
            last_assistant_message: None,
        };

        let inherited =
            h.actor
                .claim_and_queue("p1", epoch, end(StopCancelledReason::UserInterrupt));
        assert_eq!(
            inherited,
            ReportOutcome::InheritedInterrupt,
            "a child inherits the parent's interrupt"
        );

        let own = h
            .actor
            .claim_and_queue("p1", epoch, end(StopCancelledReason::MaxTurns));
        assert_eq!(
            own,
            ReportOutcome::Queued,
            "a subagent's own max-turns is its own report"
        );

        h.listen(&[HookEventName::StopCancelled, HookEventName::StopFailure]);
        h.actor.turn_report.start_next_turn();
        let failed = h.actor.claim_and_queue(
            "p2",
            h.actor.turn_report.epoch(),
            TurnEnd::Failed {
                error: StopFailureKind::ServerError,
                error_details: Some("y".repeat(2000)),
                last_assistant_message: None,
            },
        );
        assert_eq!(
            failed,
            ReportOutcome::Queued,
            "a subagent's own failure is its own report"
        );
        h.drain_turn_ends().await;

        let fired = h.fired_payloads();
        assert_eq!(fired[0]["reason"], "max_turns");
        assert_eq!(fired[0]["subagentType"], "explore");
        assert_eq!(fired[1]["hookEventName"], "stop_failure");
        assert_eq!(fired[1]["subagentType"], "explore");
        let details = fired[1]["errorDetails"].as_str().expect("a detail");
        assert!(details.ends_with("… [+1000 chars]"), "{details}");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_loop_reports_and_settles_a_cancelled_turn() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;
        let (cmd, fired) = h.spawn_loop().await;

        cmd.send(SessionCommand::Cancel(crate::session::CancelOptions {
            cancel_subagents: true,
            trigger: Some(CancelTrigger::CtrlC),
            user_initiated: true,
            ..Default::default()
        }))
        .expect("the loop is running");

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while fired.borrow().is_empty() || h.lifecycle.idles.get() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop must report and settle");

        let fired = fired.borrow();
        assert_eq!(fired.len(), 1, "the loop must dispatch the queued report");
        assert_eq!(fired[0]["hookEventName"], "stop_cancelled");
        assert_eq!(h.lifecycle.idles.get(), 1, "the loop must settle the host");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_closed_queue_leaves_the_turn_reportable() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;
        let end = || TurnEnd::Cancelled {
            reason: StopCancelledReason::UserInterrupt,
            trigger: None,
            reason_details: None,
            last_assistant_message: None,
        };

        h.close_turn_end_queue().await;
        assert_eq!(
            h.actor.report_turn_end("p1", end()),
            ReportOutcome::QueueClosed,
            "a report nobody can dispatch is not this turn's report"
        );
        assert_eq!(h.actor.turn_report.state(), TurnReportState::Free);

        h.drain_turn_ends().await;
        assert_eq!(h.actor.report_turn_end("p1", end()), ReportOutcome::Queued);
        h.drain_turn_ends().await;
        assert_eq!(h.fired(), ["stop_cancelled"]);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn draining_runs_the_worker_down_instead_of_timing_out() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;
        let _ = h.cancel(CancelTrigger::CtrlC).await;

        let queue = h.queue.take().expect("a live queue");
        let started = std::time::Instant::now();
        queue.drain().await;

        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "drain waited {:?}, so it never saw the worker exit",
            started.elapsed()
        );
        assert_eq!(h.fired(), ["stop_cancelled"], "and it still dispatched");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_the_queue_leaves_nothing_reportable() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.start_turn("p1").await;

        drop(h.queue.take().expect("a live queue"));

        assert_eq!(
            h.actor.report_turn_end(
                "p1",
                TurnEnd::Cancelled {
                    reason: StopCancelledReason::UserInterrupt,
                    trigger: None,
                    reason_details: None,
                    last_assistant_message: None,
                },
            ),
            ReportOutcome::QueueClosed
        );
        assert_eq!(h.actor.turn_report.state(), TurnReportState::Free);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_long_assistant_message_is_clipped() {
    run(async {
        let over = fuigo_hooks::event::MAX_ASSISTANT_MESSAGE_CHARS + 500;
        // Four bytes a char, the UTF-8 worst case the char budget is derived from.
        let long = || ConversationItem::assistant("\u{1f642}".repeat(over));
        let assert_clipped = |text: &str| {
            assert!(
                text.ends_with(" chars]"),
                "unclipped at {} chars",
                text.chars().count()
            );
            assert!(
                text.chars().count() <= fuigo_hooks::event::MAX_ASSISTANT_MESSAGE_CHARS + 32,
                "{} chars",
                text.chars().count()
            );
        };

        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        h.actor.chat_state_handle.push_assistant_response(long());
        h.start_turn("p1").await;
        let _ = h.cancel(CancelTrigger::CtrlC).await;
        h.drain_turn_ends().await;
        let fired = h.fired_payloads();
        assert_clipped(
            fired[0]["lastAssistantMessage"]
                .as_str()
                .expect("a last message"),
        );

        // This runs as a subagent because that branch of the gate's builder skips the work snapshot, which would need a live tool bridge to answer
        let sub = Harness::subagent().await;
        sub.actor.chat_state_handle.push_assistant_response(long());
        sub.start_turn("p1").await;
        let fuigo_hooks::event::HookPayload::SubagentStop {
            last_assistant_message,
            ..
        } = sub.actor.stop_payload_for_test().await
        else {
            panic!("a subagent gate builds SubagentStop")
        };
        assert_clipped(&last_assistant_message.expect("a last message"));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn teardown_runs_queued_reports_before_the_session_end_hooks() {
    for shutdown in [true, false] {
        run(async move {
            let mut h = Harness::new().await;
            h.listen(&[
                HookEventName::StopCancelled,
                HookEventName::SessionEnd,
                HookEventName::Stop,
            ]);
            h.start_turn("p1").await;
            let (cmd, fired) = h.spawn_loop().await;

            cmd.send(SessionCommand::Cancel(crate::session::CancelOptions {
                cancel_subagents: true,
                trigger: Some(CancelTrigger::CtrlC),
                user_initiated: true,
                ..Default::default()
            }))
            .expect("the loop is running");
            if shutdown {
                cmd.send(SessionCommand::Shutdown(
                    crate::session::ShutdownKind::CancelRunningTurn,
                ))
                .expect("the loop is running");
            }
            // The cancel is buffered, so it is handled before `recv` sees the close.
            drop(cmd);

            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while fired.borrow().len() < 3 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("teardown must run the queued report and the session-end hooks");

            let names: Vec<String> = fired
                .borrow()
                .iter()
                .filter_map(|p| p["hookEventName"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                names,
                ["stop_cancelled", "session_end", "stop"],
                "{shutdown}"
            );
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stale_completion_does_not_post_process_the_successor_turn() {
    run(async {
        let mut h = Harness::new().await;
        let _old_response = h.queue_turn("same").await;
        let stale_epoch = h.actor.turn_report.epoch();
        assert!(h.cancel(CancelTrigger::CtrlC).await.turn_stopped);

        let live_epoch = h.actor.turn_report.start_next_turn();
        let (item, mut response_rx) = super::turn_completion_emit_tests::pending_input("same");
        let handle = tokio::task::spawn_local(std::future::pending::<()>()).abort_handle();
        {
            let mut state = h.actor.state.lock().await;
            state.pending_inputs.push_back(item);
            state.running_task = Some(AgentTask::new_at_epoch("same", live_epoch, handle));
        }
        *h.actor
            .current_prompt_id
            .lock()
            .expect("current_prompt_id mutex poisoned") = Some("same".into());
        h.actor.pending_interjections.push(PendingInterjection {
            text: "keep this with the successor".into(),
            attachments: vec![],
            ..Default::default()
        });
        let idles_before = h.lifecycle.idles.get();
        let (command, _fired) = h.spawn_loop().await;
        let (processed_tx, processed_rx) = tokio::sync::oneshot::channel();

        command
            .send(SessionCommand::InjectTurnCompletion {
                prompt_id: "same".into(),
                epoch: stale_epoch,
                result: Box::new(crate::session::commands::ok_end_turn(0, None)),
                elapsed_ms: Some(0),
                processed: processed_tx,
            })
            .expect("the actor loop accepts the stale completion");
        tokio::time::timeout(std::time::Duration::from_secs(5), processed_rx)
            .await
            .expect("the stale completion is processed")
            .expect("the actor loop acknowledges the completion");
        drop(command);

        assert!(matches!(
            response_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(!h.actor.pending_interjections.is_empty());
        let state = h.actor.state.lock().await;
        assert_eq!(state.pending_inputs.len(), 1);
        let task = state
            .running_task
            .as_ref()
            .expect("successor task remains installed");
        assert_eq!((task.prompt_id.as_str(), task.epoch), ("same", live_epoch));
        assert_eq!(h.lifecycle.idles.get(), idles_before);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_completion_arriving_after_its_cancel_reports_nothing() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        let _p1 = h.queue_turn("p1").await;
        let identity = completion_identity(&h.actor);

        let _ = h.cancel(CancelTrigger::CtrlC).await;
        h.actor
            .handle_completion(
                "p1".into(),
                TurnEpoch::default(),
                &identity,
                Ok(PromptTurnOk {
                    left_out: Default::default(),
                    stop_reason: acp::StopReason::Cancelled,
                    total_tokens: 0,
                    turn_snapshot: None,
                    completion_kind: PromptCompletionKind::Cancelled {
                        category: Some(crate::session::events::CancellationCategory::MidTurnAbort),
                        context: None,
                    },
                    structured_output: None,
                    usage: None,
                    tool_overrides: None,
                }),
                Some(0),
            )
            .await;
        h.drain_turn_ends().await;

        assert_eq!(h.fired(), ["stop_cancelled"], "one turn, one report");
        assert!(!h.actor.state.lock().await.finalization_gate.is_active());
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_completion_reports_its_own_cancel_reason() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        let ok = |kind| {
            Ok(PromptTurnOk {
                left_out: Default::default(),
                stop_reason: acp::StopReason::EndTurn,
                total_tokens: 0,
                turn_snapshot: None,
                completion_kind: kind,
                structured_output: None,
                usage: None,
                tool_overrides: None,
            })
        };

        let _p1 = h.queue_turn("p1").await;
        h.actor
            .handle_completion(
                "p1".into(),
                h.actor.turn_report.epoch(),
                &completion_identity(&h.actor),
                ok(PromptCompletionKind::MaxTurnsReached { limit: 1 }),
                Some(0),
            )
            .await;

        h.actor.turn_report.start_next_turn();
        let _p2 = h.queue_turn("p2").await;
        h.actor
            .handle_completion(
                "p2".into(),
                h.actor.turn_report.epoch(),
                &completion_identity(&h.actor),
                ok(PromptCompletionKind::Cancelled {
                    category: Some(
                        crate::session::events::CancellationCategory::PermissionRejected,
                    ),
                    context: Some(crate::session::CancellationContext {
                        tool_name: Some("read_file".into()),
                        reason: Some("x".repeat(2000)),
                        hook_name: None,
                        trigger: Some(format!("ctrl_c{}", "y".repeat(2000))),
                    }),
                }),
                Some(0),
            )
            .await;
        h.drain_turn_ends().await;

        let fired = h.fired_payloads();
        assert_eq!(fired.len(), 2);
        assert_eq!(fired[0]["reason"], "max_turns");
        assert_eq!(fired[0]["promptId"], "p1");
        assert_eq!(fired[1]["reason"], "permission_rejected");
        for (field, prefix, max) in [
            (
                "cancelTrigger",
                "ctrl_c",
                fuigo_hooks::event::MAX_CANCEL_TRIGGER_CHARS,
            ),
            (
                "reasonDetails",
                "read_file: ",
                fuigo_hooks::event::MAX_STOP_ENTRY_TEXT_CHARS,
            ),
        ] {
            let text = fired[1][field]
                .as_str()
                .unwrap_or_else(|| panic!("{field}"));
            assert!(text.starts_with(prefix), "{field}: {text}");
            assert!(text.ends_with(" chars]"), "{field}: {text}");
            assert!(text.chars().count() < max + 32, "{field}: {}", text.len());
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_flush_leaves_the_queue_open() {
    run(async {
        let mut h = Harness::new().await;
        h.listen(&[HookEventName::StopCancelled]);
        for prompt_id in ["p1", "p2"] {
            h.actor.turn_report.start_next_turn();
            h.start_turn(prompt_id).await;
            let _ = h.cancel(CancelTrigger::CtrlC).await;
            h.queue.as_mut().expect("a live queue").flush().await;
        }

        h.drain_turn_ends().await;
        let fired = h.fired_payloads();
        assert_eq!(fired.len(), 2);
        assert_eq!(fired[0]["promptId"], "p1");
        assert_eq!(fired[1]["promptId"], "p2");
    })
    .await;
}

/// A gated SessionStart hook must not hold the session command loop: session end is reached while it
/// is still running, the deferred task is cancelled (bounded join), and no start event lands after end.
#[tokio::test(flavor = "current_thread")]
async fn session_end_cancels_in_flight_start_hook() {
    run(async {
        let mut h = Harness::with_hook_workspace().await;
        let _cwd = h.hook_workspace.as_ref().expect("owned hook cwd");
        h.listen(&[HookEventName::SessionStart, HookEventName::SessionEnd]);
        let gate = tempfile::TempDir::new().unwrap();
        let release = gate.path().join("release");
        let started = gate.path().join("started");
        // The hook backgrounds a grandchild: cancelling it must killpg the whole group, not just
        // SIGKILL the direct child, or the grandchild outlives the session and writes `leaked`.
        let leaked = gate.path().join("leaked");
        *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
            super::client_hooks_tests::file_registry_with_spec(
                HookEventName::SessionStart,
                &format!(
                    "sh -c 'sleep 3 && echo alive > {}' & echo $$ > '{}'; while [ ! -f '{}' ]; do sleep 0.05; done",
                    leaked.display(),
                    started.display(),
                    release.display()
                ),
            ),
        ));
        let (cmd_tx, fired) = h.spawn_loop().await;
        cmd_tx
            .send(SessionCommand::DispatchSessionStartHook {
                source: "new".into(),
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if started.exists() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("deferred start must launch the hook before cancel");
        drop(cmd_tx);

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let saw_end = fired
                    .borrow()
                    .iter()
                    .any(|e| e["hookEventName"] == "session_end");
                if saw_end {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("session-end must not wait out a gated start hook");

        std::fs::write(&release, b"go").unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let names: Vec<String> = fired
            .borrow()
            .iter()
            .filter_map(|e| e["hookEventName"].as_str().map(String::from))
            .collect();
        let end = names.iter().position(|n| n == "session_end");
        assert!(end.is_some(), "session-end missing: {names:?}");
        assert!(
            !names
                .iter()
                .skip(end.unwrap())
                .any(|n| n == "session_start"),
            "cancelled start must not fire after session-end, got {names:?}"
        );
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(
            !leaked.exists(),
            "the cancelled start hook's backgrounded grandchild outlived the session, \
             so its process group was not killpg'd"
        );
    })
    .await;
}

/// Ctrl+C on a running goal pauses it, so its timers stop and `/goal resume` continues it.
#[tokio::test(flavor = "current_thread")]
async fn ctrl_c_pauses_the_active_goal() {
    run(async {
        let mut h = Harness::new().await;
        h.start_turn("p1").await;
        set_goal_harness_for_tests(&h.actor);
        h.actor.goal_tracker.lock().create_goal(
            "goal".into(),
            "objective".into(),
            None,
            0,
            "2026-01-01T00:00:00Z".into(),
            None,
        );
        assert_eq!(
            h.actor.goal_tracker.lock().status(),
            Some(crate::session::goal_tracker::GoalStatus::Active)
        );
        let (cmd, _fired) = h.spawn_loop().await;

        cmd.send(SessionCommand::Cancel(crate::session::CancelOptions {
            cancel_subagents: true,
            trigger: Some(CancelTrigger::CtrlC),
            user_initiated: true,
            ..Default::default()
        }))
        .expect("the loop is running");

        let tracker = h.actor.goal_tracker.clone();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while tracker.lock().status()
                != Some(crate::session::goal_tracker::GoalStatus::UserPaused)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Ctrl+C must pause the active goal");
    })
    .await;
}

/// F13 harness: a real `run_session` whose session has a process scope and one SessionEnd command hook.
/// `close` reproduces what close, idle-unload and delete do: `take_session` closes the scope, then the actor drains
/// `Shutdown`. Returns the command channel (closed once the actor has returned) and when `Shutdown` was sent.
async fn f13_end_session(
    script: &str,
    timeout_ms: u64,
    close: bool,
) -> (
    Harness,
    tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    std::time::Instant,
) {
    let scope = fuigo_tools::util::ProcessScope::new();
    let mut h = Harness::with_hook_workspace_and_scope(scope.clone()).await;
    *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
        super::client_hooks_tests::file_registry_with_timeout(
            HookEventName::SessionEnd,
            script,
            timeout_ms,
        ),
    ));
    let (cmd_tx, _fired) = h.spawn_loop().await;
    if close {
        scope.kill_all();
    }
    let sent = std::time::Instant::now();
    cmd_tx
        .send(SessionCommand::Shutdown(
            crate::session::ShutdownKind::CancelRunningTurn,
        ))
        .unwrap();
    (h, cmd_tx, sent)
}

async fn f13_wait_for(path: &std::path::Path, limit: std::time::Duration) -> bool {
    tokio::time::timeout(limit, async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

/// F13: ACP `session/close` (and idle-unload, delete) closes the session's process scope before the actor drains
/// `Shutdown`. The SessionEnd command hook must still run its command; it writes to its own path, outside the session.
/// It sleeps first, as a real hook does work: a bare `echo` can finish in the spawn-to-register window even unfixed.
#[tokio::test(flavor = "current_thread")]
async fn f13_session_end_hook_runs_after_close_closed_the_scope() {
    run(async {
        let out = tempfile::TempDir::new().unwrap();
        let marker = out.path().join("session-end-ran");
        let (_h, _cmd_tx, _sent) =
            f13_end_session(&format!("sleep 1; echo ran > '{}'", marker.display()), 5000, true).await;
        assert!(
            f13_wait_for(&marker, std::time::Duration::from_secs(10)).await,
            "the SessionEnd hook never ran its command after close closed the session's process scope"
        );
    })
    .await;
}

/// F13: close does not wait on a SessionEnd hook. The actor returns (so the writer frees and close answers inside its
/// budget) while the hook is still running, and the hook then finishes on its own.
#[tokio::test(flavor = "current_thread")]
async fn f13_close_does_not_wait_on_a_running_session_end_hook() {
    run(async {
        let out = tempfile::TempDir::new().unwrap();
        let marker = out.path().join("session-end-done");
        let (_h, cmd_tx, sent) = f13_end_session(
            &format!("sleep 4; echo done > '{}'", marker.display()),
            20_000,
            true,
        )
        .await;
        let returned = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !cmd_tx.is_closed() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        let elapsed = sent.elapsed();
        assert!(returned.is_ok(), "the actor never returned");
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "the actor returned {elapsed:?} after Shutdown: it waited on the SessionEnd hook"
        );
        assert!(
            !marker.exists(),
            "the hook cannot have finished before the actor returned"
        );
        assert!(
            f13_wait_for(&marker, std::time::Duration::from_secs(10)).await,
            "the SessionEnd hook did not finish after the actor returned"
        );
    })
    .await;
}

/// F13 keeps ebbc99037's guarantee: a SessionEnd hook that runs past its own timeout is killed with its whole process
/// group, so a grandchild it backgrounded does not survive.
#[tokio::test(flavor = "current_thread")]
async fn f13_a_session_end_hook_past_its_timeout_is_killed_with_its_grandchild() {
    run(async {
        let out = tempfile::TempDir::new().unwrap();
        let started = out.path().join("started");
        let leaked = out.path().join("leaked");
        let script = format!(
            "sh -c 'sleep 3 && echo alive > {}' & echo up > '{}'; sleep 30",
            leaked.display(),
            started.display()
        );
        let (_h, _cmd_tx, _sent) = f13_end_session(&script, 1000, true).await;
        assert!(
            f13_wait_for(&started, std::time::Duration::from_secs(10)).await,
            "the SessionEnd hook never ran its command after close"
        );
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(
            !leaked.exists(),
            "the timed-out SessionEnd hook's backgrounded grandchild survived: its group was not killpg'd"
        );
    })
    .await;
}

/// F13 leaves process exit alone: `/exit`, Ctrl+D and headless `-p` end flush a session whose scope is still open,
/// and there the hook still finishes before the actor returns (the process exits right after).
#[tokio::test(flavor = "current_thread")]
async fn f13_process_exit_flush_still_runs_the_session_end_hook_inline() {
    run(async {
        let out = tempfile::TempDir::new().unwrap();
        let marker = out.path().join("session-end-inline");
        let (_h, cmd_tx, _sent) = f13_end_session(
            &format!("sleep 1; echo ran > '{}'", marker.display()),
            5000,
            false,
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !cmd_tx.is_closed() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the actor never returned");
        assert!(
            marker.exists(),
            "the flushed session returned before its SessionEnd hook finished"
        );
    })
    .await;
}

/// Runs one typed prompt to its end (a sampler error is fine) and returns the serialized conversation.
async fn prompt_and_serialize(actor: &Arc<SessionActor>, prompt_id: &str, text: &str) -> String {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        Box::pin(actor.handle_prompt(
            prompt_id,
            super::prompt_gate_tests::text_prompt(text),
            PromptMode::Agent,
            /* trace_gcs_config */ None,
            /* artifact_tracker */ None,
            /* client_identifier */ None,
            /* screen_mode */ None,
            /* verbatim */ false,
            /* send_now */ false,
            /* json_schema */ None,
            /* persist_ack */ None,
            /* parsed_prompt_tx */ None,
        )),
    )
    .await
    .expect("the turn must finish");
    serde_json::to_string(&actor.chat_state_handle.get_conversation().await)
        .expect("serialize conversation")
}

/// Waits until the loop has taken `DispatchSessionStartHook` and parked its context. The tests prompt the actor directly,
/// past the command queue that keeps a real prompt behind that command, and the loop starts up before it reads one.
async fn start_context_parked(actor: &Arc<SessionActor>) {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while actor.session_start_context.borrow().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the loop must park the start hook's context");
}

const START_CONTEXT_HOOK: &str = r#"sleep 0.3; printf '%s' '{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"deploy target is staging"}}'"#;

/// A SessionStart hook's `additionalContext` reaches the model on the first turn: the turn waits for the still-running
/// hook, and the tagged note sits ahead of the first prompt. A second turn does not repeat it.
#[tokio::test(flavor = "current_thread")]
async fn session_start_context_reaches_the_first_turn() {
    run(async {
        let mut h = Harness::with_hook_workspace().await;
        *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
            super::client_hooks_tests::file_registry_with_spec(
                HookEventName::SessionStart,
                START_CONTEXT_HOOK,
            ),
        ));
        let (cmd_tx, _fired) = h.spawn_loop().await;
        cmd_tx
            .send(SessionCommand::DispatchSessionStartHook {
                source: "startup".into(),
            })
            .unwrap();
        start_context_parked(&h.actor).await;
        let serialized = prompt_and_serialize(&h.actor, "p1", "fix the bug").await;
        let context_at = serialized
            .find("deploy target is staging")
            .unwrap_or_else(|| panic!("start context missing from the first turn: {serialized}"));
        let prompt_at = serialized.find("fix the bug").expect("prompt committed");
        assert!(context_at < prompt_at, "context must open the conversation");
        assert!(
            serialized.contains("Context from SessionStart hook '"),
            "context must carry the hook note label: {serialized}"
        );
        let serialized = prompt_and_serialize(&h.actor, "p2", "and the docs").await;
        assert_eq!(
            serialized.matches("deploy target is staging").count(),
            1,
            "delivered once: {serialized}"
        );
        drop(cmd_tx);
    })
    .await;
}

/// No SessionStart hook, or a subagent session: nothing is parked, so the first turn never waits and gets no note.
#[tokio::test(flavor = "current_thread")]
async fn session_start_context_is_not_parked_without_a_hook_or_in_a_subagent() {
    run(async {
        for subagent in [false, true] {
            let mut h = if subagent {
                Harness::subagent().await
            } else {
                Harness::with_hook_workspace().await
            };
            if subagent {
                *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
                    super::client_hooks_tests::file_registry_with_spec(
                        HookEventName::SessionStart,
                        START_CONTEXT_HOOK,
                    ),
                ));
            }
            let (cmd_tx, _fired) = h.spawn_loop().await;
            cmd_tx
                .send(SessionCommand::DispatchSessionStartHook {
                    source: "startup".into(),
                })
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(
                h.actor.session_start_context.borrow().is_none(),
                "subagent={subagent}: nothing parked"
            );
            let serialized = prompt_and_serialize(&h.actor, "p1", "fix the bug").await;
            assert!(
                !serialized.contains("SessionStart hook"),
                "subagent={subagent}: no note: {serialized}"
            );
            drop(cmd_tx);
        }
    })
    .await;
}

/// Releases a held hook on drop, so a failing assert never leaves its process waiting.
struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

/// A SessionStart hook that outlasts the wait cap (its own timeout is 120 s) does not hold the first turn past
/// `SESSION_START_CONTEXT_WAIT`, and its context is not lost: released later, it lands on the next turn, ahead of that
/// prompt, once.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: the hook's release and done files live in a test-owned temp dir"
)]
#[tokio::test(flavor = "current_thread")]
async fn slow_session_start_context_waits_only_the_cap_and_lands_on_the_next_turn() {
    run(async {
        let gate = tempfile::TempDir::new().unwrap();
        let release = gate.path().join("release");
        let done = gate.path().join("done");
        let _release_guard = ReleaseOnDrop(release.clone());
        let script = format!(
            r#"until [ -e '{}' ]; do sleep 0.05; done; touch '{}'; printf '%s' '{{"hookSpecificOutput":{{"hookEventName":"SessionStart","additionalContext":"late deploy target"}}}}'"#,
            release.display(),
            done.display()
        );
        let mut h = Harness::with_hook_workspace().await;
        *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
            super::client_hooks_tests::file_registry_with_timeout(
                HookEventName::SessionStart,
                &script,
                120_000,
            ),
        ));
        let (cmd_tx, _fired) = h.spawn_loop().await;
        cmd_tx
            .send(SessionCommand::DispatchSessionStartHook {
                source: "startup".into(),
            })
            .unwrap();
        start_context_parked(&h.actor).await;
        let started = std::time::Instant::now();
        let serialized = prompt_and_serialize(&h.actor, "p1", "fix the bug").await;
        let waited = started.elapsed();
        assert!(
            waited < SESSION_START_CONTEXT_WAIT + std::time::Duration::from_secs(5),
            "the first turn must not wait out the hook's own timeout: {waited:?}"
        );
        assert!(
            !serialized.contains("late deploy target"),
            "the hook has not finished: {serialized}"
        );
        assert!(
            h.actor.session_start_context.borrow().is_some(),
            "late context stays parked"
        );

        std::fs::write(&release, "").expect("release the hook");
        let arrived = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while h
                .actor
                .session_start_context
                .borrow()
                .as_ref()
                .is_some_and(|(_, rx)| rx.is_empty())
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(arrived.is_ok(), "the released hook must report its context");
        assert!(done.exists(), "the hook ran to its end");
        let serialized = prompt_and_serialize(&h.actor, "p2", "and the docs").await;
        let context_at = serialized
            .find("late deploy target")
            .unwrap_or_else(|| panic!("late context missing from the next turn: {serialized}"));
        let prompt_at = serialized.find("and the docs").expect("prompt committed");
        assert!(context_at < prompt_at, "context sits ahead of the prompt it arrived with");
        assert_eq!(
            serialized.matches("late deploy target").count(),
            1,
            "delivered once: {serialized}"
        );
        drop(cmd_tx);
    })
    .await;
}

/// What a spawned child is handed: the serialized notes the parent's SubagentStart hooks produced, or `None` when the
/// slot was dropped unsent. Never waits past the bound a child waits.
async fn subagent_start_notes(
    id: &str,
    registry: Option<fuigo_hooks::discovery::HookRegistry>,
) -> Option<String> {
    let h = Harness::with_hook_workspace().await;
    *h.actor.hook_registry.borrow_mut() = registry.map(Arc::new);
    let slot = crate::agent::subagent::expect_start_context(&h.actor.session_info.id.0, id);
    let update = crate::extensions::notification::SessionUpdate::SubagentSpawned {
        subagent_id: id.into(),
        parent_session_id: "parent".into(),
        spawned_by: None,
        parent_prompt_id: None,
        child_session_id: id.into(),
        subagent_type: "explore".into(),
        description: "scan".into(),
        effective_context_source: None,
        context_normalized: false,
        capability_mode: None,
        persona: None,
        role: None,
        model: None,
        resumed_from: None,
        workflow_run_id: None,
        tool_call_id: None,
        background: false,
        worktree_path: None,
    };
    h.actor
        .handle_fuigo_session_notification(crate::extensions::notification::SessionNotification {
            session_id: h.actor.session_info.id.clone(),
            update,
            meta: None,
        })
        .await;
    let notes = tokio::time::timeout(std::time::Duration::from_secs(5), slot)
        .await
        .expect("a child is never left waiting past the bound")
        .ok()?;
    Some(serde_json::to_string(&notes).expect("serialize notes"))
}

/// A SubagentStart hook's `additionalContext` is handed to the child as a tagged note; a hook that exits non-zero,
/// prints invalid JSON or times out hands it nothing, and with no registry the slot is dropped so the child proceeds.
#[tokio::test(flavor = "current_thread")]
async fn subagent_start_context_reaches_the_child_and_failures_never_block_it() {
    run(async {
        let ok = r#"printf '%s' '{"hookSpecificOutput":{"hookEventName":"SubagentStart","additionalContext":"use the staging db"}}'"#;
        let notes = subagent_start_notes(
            "ctx-ok",
            Some(super::client_hooks_tests::file_registry_with_spec(HookEventName::SubagentStart, ok)),
        )
        .await
        .expect("sent");
        assert!(notes.contains("use the staging db"), "{notes}");
        assert!(notes.contains("Context from SubagentStart hook '"), "{notes}");

        let failing = r#"printf '%s' '{"hookSpecificOutput":{"additionalContext":"nope"}}'; exit 1"#;
        let invalid = "printf 'not json'";
        for (id, script) in [("ctx-exit", failing), ("ctx-json", invalid)] {
            let notes = subagent_start_notes(
                id,
                Some(super::client_hooks_tests::file_registry_with_spec(HookEventName::SubagentStart, script)),
            )
            .await
            .expect("sent");
            assert_eq!(notes, "[]", "{id}");
        }
        let notes = subagent_start_notes(
            "ctx-timeout",
            Some(super::client_hooks_tests::file_registry_with_timeout(HookEventName::SubagentStart, "sleep 30", 300)),
        )
        .await
        .expect("sent");
        assert_eq!(notes, "[]", "a timed-out hook adds nothing");
        assert!(subagent_start_notes("ctx-none", None).await.is_none());
    })
    .await;
}

/// Parallel children each get their own SubagentStart hook run at once: two spawns with a 2 s hook both have their note
/// within one hook's time plus slack, not two hooks' time.
#[tokio::test(flavor = "current_thread")]
async fn parallel_subagent_start_hooks_run_concurrently() {
    run(async {
        let h = Harness::with_hook_workspace().await;
        let slow = r#"sleep 2; printf '%s' '{"hookSpecificOutput":{"hookEventName":"SubagentStart","additionalContext":"use the staging db"}}'"#;
        *h.actor.hook_registry.borrow_mut() = Some(Arc::new(
            super::client_hooks_tests::file_registry_with_spec(HookEventName::SubagentStart, slow),
        ));
        let mut slots = Vec::new();
        let started = std::time::Instant::now();
        for _ in 0..2 {
            let id = format!("par-{}", uuid::Uuid::new_v4());
            slots.push(crate::agent::subagent::expect_start_context(&h.actor.session_info.id.0, &id));
            let update = crate::extensions::notification::SessionUpdate::SubagentSpawned {
                subagent_id: id.clone(),
                parent_session_id: "parent".into(),
                spawned_by: None,
                parent_prompt_id: None,
                child_session_id: id,
                subagent_type: "explore".into(),
                description: "scan".into(),
                effective_context_source: None,
                context_normalized: false,
                capability_mode: None,
                persona: None,
                role: None,
                model: None,
                resumed_from: None,
                workflow_run_id: None,
                tool_call_id: None,
                background: false,
                worktree_path: None,
            };
            h.actor
                .handle_fuigo_session_notification(crate::extensions::notification::SessionNotification {
                    session_id: h.actor.session_info.id.clone(),
                    update,
                    meta: None,
                })
                .await;
        }
        for slot in slots {
            let notes = tokio::time::timeout(std::time::Duration::from_millis(3500), slot)
                .await
                .expect("both children get their note within one hook's time")
                .expect("sent");
            assert!(serde_json::to_string(&notes).unwrap().contains("use the staging db"));
        }
        assert!(started.elapsed() < std::time::Duration::from_millis(3800), "{:?}", started.elapsed());
    })
    .await;
}
