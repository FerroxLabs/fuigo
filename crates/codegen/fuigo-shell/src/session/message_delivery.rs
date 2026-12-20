use std::sync::Arc;

use fuigo_message_delivery_core::{
    AgentSource, DeliveryEnvelope, DeliveryIdentity, HumanSource, Operation, OperationSet,
    authorize_operation,
};
use fuigo_tools::implementations::fuigo_build::task::coordinator::ActiveMessageAdmission;
use fuigo_tools::implementations::fuigo_build::task::types::{
    ActiveAgentMessageDelivery, ActiveAgentMessageOperation,
};
use tokio::sync::{mpsc, oneshot};

use super::SessionCommand;

#[cfg(test)]
thread_local! {
    static HUMAN_SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_human_send_count() -> usize {
    HUMAN_SENDS.with(|count| count.replace(0))
}

pub(crate) struct HumanMessageId(String);
pub(crate) struct HumanPromptId(String);
pub(crate) type HumanDeliveryIdentity = DeliveryIdentity<HumanMessageId, HumanPromptId>;

pub(crate) fn human_delivery_identity(prompt_id: String) -> HumanDeliveryIdentity {
    DeliveryIdentity::new(HumanMessageId(prompt_id.clone()), HumanPromptId(prompt_id))
}

pub(crate) struct HumanPromptContent {
    pub(crate) prompt_blocks: Vec<agent_client_protocol::ContentBlock>,
    pub(crate) prompt_mode: crate::session::plan_mode::PromptMode,
    pub(crate) artifact_upload_ctx: Option<crate::upload::manifest::ArtifactUploadContext>,
    pub(crate) client_identifier: Option<String>,
    pub(crate) screen_mode: Option<String>,
    pub(crate) verbatim: bool,
    pub(crate) traceparent: Option<String>,
    pub(crate) json_schema: Option<serde_json::Value>,
    pub(crate) tool_overrides_update: Option<fuigo_sampling_types::ToolOverridesUpdate>,
    /// `PromptOrigin::User` for a client prompt; `SchedulerFired` only for a ticket-verified cron fire.
    pub(crate) origin: crate::session::PromptOrigin,
    pub(crate) terminal: Option<u64>,
    pub(crate) respond_to: oneshot::Sender<crate::session::commands::PromptTurnResult>,
    pub(crate) parsed_prompt_tx:
        Option<oneshot::Sender<crate::session::commands::ParsedPromptInfo>>,
}

impl HumanPromptContent {
    fn into_command(self, prompt_id: String) -> SessionCommand {
        SessionCommand::Prompt {
            prompt_id,
            prompt_blocks: self.prompt_blocks,
            prompt_mode: self.prompt_mode,
            artifact_upload_ctx: self.artifact_upload_ctx,
            client_identifier: self.client_identifier,
            screen_mode: self.screen_mode,
            verbatim: self.verbatim,
            traceparent: self.traceparent,
            json_schema: self.json_schema,
            send_now: false,
            admission: None,
            origin: self.origin,
            peer_terminal: self.terminal,
            tool_overrides_update: self.tool_overrides_update,
            respond_to: self.respond_to,
            prompt_admitted: None,
            persist_ack: None,
            parsed_prompt_tx: self.parsed_prompt_tx,
        }
    }
}

pub(crate) struct ResidentHumanGrant {
    target_session_id: String,
}

impl ResidentHumanGrant {
    pub(crate) fn new(target_session_id: String) -> Self {
        Self { target_session_id }
    }
}

pub(crate) enum HumanDeliveryError {
    Rejected,
    Unsupported,
    ChannelClosed(String),
}

pub(crate) struct AgentMessageId(String);
pub(crate) struct AgentPromptId(String);
pub(crate) type AgentDeliveryIdentity = DeliveryIdentity<AgentMessageId, AgentPromptId>;

pub(crate) fn agent_delivery_identity(message_id: String) -> AgentDeliveryIdentity {
    DeliveryIdentity::new(
        AgentMessageId(message_id.clone()),
        AgentPromptId(format!("parent-message-{message_id}")),
    )
}

pub(crate) fn delivery_operation(operation: ActiveAgentMessageOperation) -> Operation {
    match operation {
        ActiveAgentMessageOperation::Queue => Operation::Queue,
        ActiveAgentMessageOperation::Steer => Operation::Steer,
        ActiveAgentMessageOperation::Interject => Operation::Interject,
    }
}

/// Peer envelopes handed to one session that its actor has not answered yet. Past this the hand-in answers
/// `rate_limited` without queueing, so a stalled actor cannot make the command channel grow without bound.
pub(crate) const MAX_PEER_IN_FLIGHT: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PeerOwner {
    pub(crate) client: u64,
    pub(crate) generation: u64,
    auto_answer: bool,
}

impl PeerOwner {
    pub(crate) fn new(client: u64, generation: u64, auto_answer: bool) -> Self {
        Self {
            client,
            generation,
            auto_answer,
        }
    }

    pub(crate) fn auto_answers(self) -> bool {
        self.auto_answer
    }
}

/// What the peer inbox may read about a session without asking its actor: whether it is opted in (set by the admission
/// state when its configuration changes) and how many peer envelopes are in flight. Shared by the session's admission
/// state, its handle and its directory entry.
#[derive(Default)]
pub(crate) struct PeerGate {
    opted_in: std::sync::atomic::AtomicBool,
    in_flight: std::sync::atomic::AtomicUsize,
    remote_in_flight: std::sync::atomic::AtomicUsize,
    interactive: std::sync::atomic::AtomicBool,
    machine_on: std::sync::atomic::AtomicBool,
    owner: std::sync::Mutex<(Option<PeerOwnerBinding>, u64)>,
    machine_seen: std::sync::atomic::AtomicBool,
    tool_surface: std::sync::Mutex<Option<PeerToolSurface>>,
    /// R-443: while a turn started by an automatically delivered remote message runs, the tools its admission approved
    /// (client name to definition JSON). `None` for every other turn.
    turn_tools: std::sync::Mutex<Option<std::collections::BTreeMap<String, String>>>,
    /// Packet 11: idle watches and hold notices for messages this session received (S9).
    pub(crate) watches: super::peer_watch::WatchBook,
}

impl std::fmt::Debug for PeerGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerGate")
            .field("opted_in", &self.client_opted_in())
            .field("in_flight", &self.in_flight())
            .finish_non_exhaustive()
    }
}

struct PeerOwnerBinding {
    owner: PeerOwner,
    leader: Option<(crate::leader::drivers::OwnerBoard, String)>,
}

fn turn_tool_key(def: &fuigo_tools::types::definition::ToolDefinition) -> String {
    serde_json::to_string(def).unwrap_or_default()
}

struct PeerToolSurface {
    toolset: std::sync::Weak<fuigo_tools::registry::types::FinalizedToolset>,
    revision: u64,
    fingerprint: u64,
    safe: bool,
}

impl PeerGate {
    pub(crate) fn set_opted_in(&self, value: bool) {
        self.opted_in
            .store(value, std::sync::atomic::Ordering::SeqCst);
    }

    /// The client's own opt-in, ignoring the remote-attached fact (the event pump's lifetime follows this).
    pub(crate) fn client_opted_in(&self) -> bool {
        self.opted_in.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn is_opted_in(&self) -> bool {
        // S4.1: while a remote client is attached to this process no session is addressable, whatever `opted_in` says.
        self.opted_in.load(std::sync::atomic::Ordering::SeqCst)
            && !crate::peer_inbox::driver::remote_attached()
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn set_interactive(&self) {
        self.interactive
            .store(true, std::sync::atomic::Ordering::Release);
        self.machine_on
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn interactive(&self) -> bool {
        self.interactive.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn remote_eligible(&self) -> bool {
        self.machine_available() && self.is_opted_in()
    }

    pub(crate) fn machine_available(&self) -> bool {
        self.interactive() && self.machine_on.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn set_machine_off(&self) {
        self.machine_on
            .store(false, std::sync::atomic::Ordering::Release);
        self.set_owner(None);
    }

    pub(crate) fn owner(&self) -> Option<PeerOwner> {
        self.owner_stamp().map(|(owner, _)| owner)
    }

    pub(crate) fn owner_stamp(&self) -> Option<(PeerOwner, u64)> {
        let slot = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = slot.0.as_ref()?;
        if let Some((board, session)) = &binding.leader
            && board.owner_client(session).map(|id| id.0) != Some(binding.owner.client)
        {
            return None;
        }
        Some((binding.owner, slot.1))
    }

    pub(crate) fn set_owner(&self, owner: Option<PeerOwner>) {
        self.bind_owner(owner, None);
    }

    pub(crate) fn bind_owner(
        &self,
        owner: Option<PeerOwner>,
        leader: Option<(crate::leader::drivers::OwnerBoard, String)>,
    ) {
        let mut slot = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        if slot.0.as_ref().map(|binding| binding.owner) != owner {
            let Some(revision) = slot.1.checked_add(1) else {
                slot.0 = None;
                return;
            };
            slot.1 = revision;
        }
        if owner.is_some() {
            self.set_interactive();
        }
        slot.0 = owner.map(|owner| PeerOwnerBinding { owner, leader });
    }

    pub(crate) fn detach_owner(&self, client: u64) {
        let mut slot = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        if slot
            .0
            .as_ref()
            .is_some_and(|binding| binding.owner.client == client)
        {
            slot.0 = None;
        }
    }

    pub(crate) fn machine_seen(&self) -> bool {
        self.machine_seen.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn mark_machine_seen(&self) {
        self.machine_seen
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn tool_surface(&self) -> (u64, bool) {
        self.tool_surface
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or((0, false), |surface| (surface.revision, surface.safe))
    }

    pub(crate) fn set_tool_surface(
        &self,
        toolset: Arc<fuigo_tools::registry::types::FinalizedToolset>,
    ) {
        let (safe, fingerprint) = toolset.peer_receiving_surface();
        let toolset = Arc::downgrade(&toolset);
        let mut locked = self.tool_surface.lock().unwrap_or_else(|e| e.into_inner());
        if locked.as_ref().is_some_and(|surface| {
            std::sync::Weak::ptr_eq(&surface.toolset, &toolset)
                && surface.fingerprint == fingerprint
        }) {
            return;
        }
        let revision = locked
            .as_ref()
            .map_or(1, |surface| surface.revision.saturating_add(1));
        *locked = Some(PeerToolSurface {
            revision,
            toolset,
            fingerprint,
            safe,
        });
    }

    /// R-443: fix the running turn's tools to `defs`, the set the automatic-delivery check just approved.
    pub(crate) fn seal_turn_tools(&self, defs: &[fuigo_tools::types::definition::ToolDefinition]) {
        let sealed = defs
            .iter()
            .map(|def| (def.function.name.clone(), turn_tool_key(def)))
            .collect();
        // A seal already up keeps the earlier, narrower set (R-459 (3)).
        self.turn_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(sealed);
    }

    pub(crate) fn unseal_turn_tools(&self) {
        *self.turn_tools.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn turn_tools_sealed(&self) -> bool {
        self.turn_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Whether the running turn may offer or run `def`: always outside a sealed turn; inside one only a tool of the
    /// approved set whose definition is unchanged (a changed definition counts as new).
    pub(crate) fn turn_tool_approved(
        &self,
        def: &fuigo_tools::types::definition::ToolDefinition,
    ) -> bool {
        self.turn_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_none_or(|sealed| sealed.get(&def.function.name) == Some(&turn_tool_key(def)))
    }

    /// Take one in-flight slot, or `None` at the cap. The slot is returned when the guard drops (also if the caller's
    /// future is dropped).
    fn enter(self: &Arc<Self>, remote: bool) -> Option<PeerSlot> {
        use std::sync::atomic::Ordering::SeqCst;
        let reserve = |counter: &std::sync::atomic::AtomicUsize, cap| {
            counter
                .fetch_update(SeqCst, SeqCst, |cur| (cur < cap).then_some(cur + 1))
                .is_ok()
        };
        if remote && !reserve(&self.remote_in_flight, MAX_PEER_IN_FLIGHT / 2) {
            return None;
        }
        if !reserve(&self.in_flight, MAX_PEER_IN_FLIGHT) {
            if remote {
                self.remote_in_flight.fetch_sub(1, SeqCst);
            }
            return None;
        }
        Some(PeerSlot(Arc::clone(self), remote))
    }
}

/// One in-flight slot. It travels inside the session command, so it is freed when the ACTOR is done with the command (or
/// the command is dropped unread), not when the caller gives up waiting: an abandoned send still counts while queued.
#[derive(Debug)]
pub struct PeerSlot(Arc<PeerGate>, bool);

impl Drop for PeerSlot {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.0.in_flight.fetch_sub(1, SeqCst);
        if self.1 {
            self.0.remote_in_flight.fetch_sub(1, SeqCst);
        }
    }
}

#[derive(Clone)]
pub(crate) struct MessageDeliveryHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    target_session_id: String,
    gate: Arc<PeerGate>,
}

impl MessageDeliveryHandle {
    pub(crate) fn new(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        target_session_id: String,
    ) -> Self {
        Self {
            cmd_tx,
            target_session_id,
            gate: Arc::default(),
        }
    }

    /// Share the session's gate (opt-in state and in-flight count) with this handle.
    pub(crate) fn with_gate(mut self, gate: Arc<PeerGate>) -> Self {
        self.gate = gate;
        self
    }

    pub(crate) fn peer_gate(&self) -> &Arc<PeerGate> {
        &self.gate
    }

    pub(crate) fn send_human(
        &self,
        envelope: DeliveryEnvelope<
            HumanSource,
            ResidentHumanGrant,
            HumanPromptContent,
            HumanDeliveryIdentity,
        >,
    ) -> Result<(), HumanDeliveryError> {
        #[cfg(test)]
        HUMAN_SENDS.with(|count| count.set(count.get() + 1));
        let (operation, content, identity, grant) = envelope.into_parts();
        let (HumanMessageId(message_id), HumanPromptId(prompt_id)) = identity.into_parts();
        if grant.target_session_id != self.target_session_id || message_id != prompt_id {
            return Err(HumanDeliveryError::Rejected);
        }
        if authorize_operation(OperationSet::QUEUE, operation).is_err() {
            return Err(HumanDeliveryError::Unsupported);
        }
        self.cmd_tx
            .send(content.into_command(prompt_id))
            .map_err(|error| HumanDeliveryError::ChannelClosed(error.to_string()))
    }

    /// Deliver a message from a peer session into this session (peer messaging, in-process only).
    ///
    /// Refuses without sending anything when `features.peer_messaging` is off. The session runs the full admission decision
    /// (opt-in, inbound policy, sender and receiver mode, operator) before anything can reach the prompt queue; there is no
    /// path from this call to the queue that skips it. The peer inbox calls it in a later packet.
    pub(crate) async fn deliver_peer_message(
        &self,
        envelope: fuigo_peer::Envelope,
    ) -> super::peer_admission::PeerSubmit {
        self.hand_in_peer(envelope, false, None).await
    }

    /// Packet 11: a watch-only send (empty body + `watch`) goes through the same bounded hand-in and the same admission gate as a
    /// message, but is only judged: `Outcome(Delivered {})` means "admitted, register the watch"; nothing is stored or queued.
    pub(crate) async fn probe_peer_watch(
        &self,
        envelope: fuigo_peer::Envelope,
    ) -> super::peer_admission::PeerSubmit {
        self.hand_in_peer(envelope, true, None).await
    }

    pub(crate) async fn deliver_machine_peer(
        &self,
        envelope: fuigo_peer::Envelope,
        origin: crate::peer_inbox::xpeer::RemoteMessage,
    ) -> super::peer_admission::PeerSubmit {
        self.hand_in_peer(envelope, false, Some(origin)).await
    }

    async fn hand_in_peer(
        &self,
        envelope: fuigo_peer::Envelope,
        probe: bool,
        origin: Option<crate::peer_inbox::xpeer::RemoteMessage>,
    ) -> super::peer_admission::PeerSubmit {
        use super::peer_admission::PeerSubmit;
        use super::peer_message::peer_messaging_enabled;
        if !peer_messaging_enabled() {
            return PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Rejected {
                reason: fuigo_peer::RejectReason::Unavailable,
            });
        }
        // Bounded hand-in: at the cap nothing is queued (the cap is per session, the counter is returned on drop).
        let Some(slot) = self.gate.enter(origin.is_some()) else {
            return PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Rejected {
                reason: fuigo_peer::RejectReason::RateLimited,
            });
        };
        let (respond_to, response_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::PeerMessage {
                envelope: Box::new(envelope),
                origin,
                respond_to,
                slot,
                probe,
            })
            .is_err()
        {
            return PeerSubmit::SessionClosed;
        }
        response_rx.await.unwrap_or(PeerSubmit::SessionClosed)
    }

    /// Record a typed notice about a message this session sent, in its notice ring. Fire and forget; nothing is stored
    /// with the flag off. The caller passes only an id it matched against its own sends.
    pub(crate) fn record_sent_notice(&self, message_id: &str, kind: fuigo_peer::NoticeKind) {
        self.record_sent_notice_from(message_id, kind, None);
    }

    pub(crate) fn record_sent_notice_from(
        &self,
        message_id: &str,
        kind: fuigo_peer::NoticeKind,
        remote: Option<fuigo_peer::host::RemoteDisplay>,
    ) {
        if !super::peer_message::peer_messaging_enabled() {
            return;
        }
        let (respond_to, _rx) = oneshot::channel();
        let _ = self.cmd_tx.send(SessionCommand::PeerAdmission {
            cmd: super::peer_admission::PeerAdminCmd::SentNotice {
                message_id: message_id.to_owned(),
                kind,
                remote,
            },
            respond_to,
        });
    }

    /// Packet 11: tell the session a notice about a message it sent (`kind` `None` = `outcome unknown`); the session records it
    /// and wakes the model with fixed text. Fire and forget; nothing happens with the flag off.
    pub(crate) fn record_sent_notice_wake(
        &self,
        message_id: &str,
        kind: Option<fuigo_peer::NoticeKind>,
        target: String,
    ) {
        if !super::peer_message::peer_messaging_enabled() {
            return;
        }
        let (respond_to, _rx) = oneshot::channel();
        let _ = self.cmd_tx.send(SessionCommand::PeerAdmission {
            cmd: super::peer_admission::PeerAdminCmd::SentNoticeWake {
                message_id: message_id.to_owned(),
                kind,
                target,
            },
            respond_to,
        });
    }

    pub(crate) async fn send(
        &self,
        envelope: DeliveryEnvelope<
            AgentSource,
            OwnedActiveDescendantGrant,
            Arc<str>,
            AgentDeliveryIdentity,
        >,
        receipt_sink: mpsc::Sender<crate::agent::subagent::PromptTurnReceipt>,
        parent_telemetry_ctx: fuigo_telemetry::TelemetryCtx,
    ) -> ActiveMessageAdmission {
        let (operation, content, identity, grant) = envelope.into_parts();
        let delivery = grant.delivery;
        if grant.target_session_id != self.target_session_id {
            return ActiveMessageAdmission::Rejected;
        }
        let message = delivery.message();
        let (AgentMessageId(message_id), AgentPromptId(prompt_id)) = identity.into_parts();
        if content != message.text
            || message_id != message.message_id
            || prompt_id != format!("parent-message-{}", message.message_id)
        {
            return ActiveMessageAdmission::Rejected;
        }
        if operation != delivery_operation(delivery.operation())
            || authorize_operation(OperationSet::QUEUE_STEER_AND_INTERJECT, operation).is_err()
        {
            return ActiveMessageAdmission::Unsupported;
        }

        let (respond_to, response_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ParentAgentMessage {
                delivery,
                receipt_sink,
                parent_telemetry_ctx,
                respond_to,
            })
            .is_err()
        {
            return ActiveMessageAdmission::ChannelClosed;
        }
        response_rx
            .await
            .unwrap_or(ActiveMessageAdmission::ChannelClosed)
    }
}

pub(crate) struct OwnedActiveDescendantGrant {
    target_session_id: String,
    delivery: ActiveAgentMessageDelivery,
}

impl OwnedActiveDescendantGrant {
    pub(crate) fn new(target_session_id: String, delivery: ActiveAgentMessageDelivery) -> Self {
        Self {
            target_session_id,
            delivery,
        }
    }
}

/// Test support for the peer inbox (packet 8d): a delivery handle whose "session" reports every peer envelope on the
/// returned channel and answers it with `answer`; `None` never answers (the delivery call then waits forever).
/// Lives here so the `peer_inbox` sources never name the command type (their source-pin test forbids it).
/// Must be called inside a tokio runtime.
#[cfg(test)]
pub(crate) fn peer_test_session(
    session_id: &str,
    answer: Option<super::peer_admission::PeerSubmit>,
) -> (
    MessageDeliveryHandle,
    mpsc::UnboundedReceiver<fuigo_peer::Envelope>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut parked = Vec::new();
        while let Some(cmd) = cmd_rx.recv().await {
            if let SessionCommand::PeerMessage {
                envelope,
                respond_to,
                ..
            } = cmd
            {
                let _ = seen_tx.send(*envelope);
                match &answer {
                    Some(a) => {
                        let _ = respond_to.send(a.clone());
                    }
                    None => parked.push(respond_to),
                }
            }
        }
    });
    (
        MessageDeliveryHandle::new(cmd_tx, session_id.to_owned()).with_gate(opted_in_gate()),
        seen_rx,
    )
}

/// A gate for a test session that is opted in (the directory only offers opted-in sessions).
#[cfg(test)]
pub(crate) fn opted_in_gate() -> Arc<PeerGate> {
    let gate = Arc::new(PeerGate::default());
    gate.set_opted_in(true);
    gate
}

/// Test support (packet 8e): a delivery handle whose "session" reports each typed sent-message notice it is given.
#[cfg(test)]
pub(crate) fn peer_test_notice_session(
    session_id: &str,
) -> (
    MessageDeliveryHandle,
    mpsc::UnboundedReceiver<(String, fuigo_peer::NoticeKind)>,
) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            if let SessionCommand::PeerAdmission { cmd, .. } = cmd {
                match cmd {
                    super::peer_admission::PeerAdminCmd::SentNotice {
                        message_id, kind, ..
                    } => {
                        let _ = seen_tx.send((message_id, kind));
                    }
                    super::peer_admission::PeerAdminCmd::SentNoticeWake {
                        message_id,
                        kind: Some(kind),
                        ..
                    } => {
                        let _ = seen_tx.send((message_id, kind));
                    }
                    _ => {}
                }
            }
        }
    });
    (
        MessageDeliveryHandle::new(cmd_tx, session_id.to_owned()).with_gate(opted_in_gate()),
        seen_rx,
    )
}

/// Test support (XP/X3, R-467 (1)): a session that runs the real admission `state` on every peer message (`live` as
/// the session would pass it; admitted counts as delivered, no model) and reports each typed notice about a message it
/// sent, so one double both receives and sends. Lives here so the `peer_inbox` sources never name the command type.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn peer_test_admission_session(
    session_id: &str,
    state: Arc<super::peer_admission::PeerAdmissionState>,
    live: super::peer_admission::Live,
) -> (
    MessageDeliveryHandle,
    mpsc::UnboundedReceiver<(String, fuigo_peer::NoticeKind)>,
) {
    use super::peer_admission::{PeerAdminCmd, PeerSubmit, Submitted, now_mono};
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    let handle = MessageDeliveryHandle::new(cmd_tx, session_id.to_owned()).with_gate(state.gate());
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::PeerMessage {
                    envelope,
                    origin,
                    respond_to,
                    ..
                } => {
                    let outcome =
                        match state.submit_with_origin(*envelope, now_mono(), &live, origin) {
                            Submitted::Done(outcome) => outcome,
                            Submitted::Enqueue => fuigo_peer::DeliveryOutcome::Delivered {},
                        };
                    let _ = respond_to.send(PeerSubmit::Outcome(outcome));
                }
                SessionCommand::PeerAdmission {
                    cmd:
                        PeerAdminCmd::SentNotice {
                            message_id, kind, ..
                        }
                        | PeerAdminCmd::SentNoticeWake {
                            message_id,
                            kind: Some(kind),
                            ..
                        },
                    ..
                } => {
                    let _ = seen_tx.send((message_id, kind));
                }
                _ => {}
            }
        }
    });
    (handle, seen_rx)
}

#[cfg(test)]
#[path = "message_delivery_tests.rs"]
mod tests;
