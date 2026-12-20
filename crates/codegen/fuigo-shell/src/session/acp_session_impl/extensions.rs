//! Composition root for the session's extensions: each lives in its own submodule and installs itself here.

use std::rc::Rc;
use std::sync::Weak;

use fuigo_agent_lifecycle::LocalExtensionRegistry;
use fuigo_agent_lifecycle::LocalExtensionRegistryBuilder;

use super::*;

#[path = "extensions/idle_compact.rs"]
mod idle_compact;
#[path = "extensions/idle_prompt.rs"]
mod idle_prompt;

/// An event that asks for the user's attention, delivered through the vendor-compatible `Notification` hook.
pub(super) struct NotificationEvent {
    pub(super) notification_type: &'static str,
    pub(super) message: Option<String>,
    pub(super) title: Option<String>,
    pub(super) level: Option<String>,
}

/// Sink that extensions emit [`NotificationEvent`]s through, fire and forget; the host owns delivery.
pub(super) trait NotificationEventSink {
    fn emit(&self, event: NotificationEvent);
}

/// The host's sink.
/// Holds the actor weakly, so extensions cannot keep a dead session alive; emitting on a gone session is a no-op.
struct SessionNotificationSink {
    session: Weak<SessionActor>,
}

impl NotificationEventSink for SessionNotificationSink {
    fn emit(&self, event: NotificationEvent) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        tokio::task::spawn_local(async move {
            session
                .dispatch_notification_hook(
                    event.notification_type,
                    event.message,
                    event.title,
                    event.level,
                )
                .await;
        });
    }
}

/// What the idle compaction extension asks of the session.
#[async_trait::async_trait(?Send)]
pub(super) trait IdleCompactionHost {
    /// The session could compact when idle: feature on, not turned off by a failure, interactive, not a subagent.
    fn idle_compaction_allowed(&self) -> bool;
    /// Start one idle attempt as its own task: cancelling the extension's timer can never stop a history write halfway.
    fn start_idle_compaction(&self);
    /// A turn is starting: cancel a running idle apply and return once it has unwound.
    async fn cancel_idle_apply(&self);
}

/// The host's side, weak like [`SessionNotificationSink`]: a gone session does nothing.
struct SessionIdleCompactionHost {
    session: Weak<SessionActor>,
}

#[async_trait::async_trait(?Send)]
impl IdleCompactionHost for SessionIdleCompactionHost {
    fn idle_compaction_allowed(&self) -> bool {
        self.session
            .upgrade()
            .is_some_and(|session| session.idle_compaction_allowed())
    }

    fn start_idle_compaction(&self) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        tokio::task::spawn_local(async move {
            session.idle_compact().await;
        });
    }

    async fn cancel_idle_apply(&self) {
        if let Some(session) = self.session.upgrade() {
            session.cancel_idle_apply().await;
        }
    }
}

/// Frozen at session construction; registration order is dispatch order.
pub(super) fn session_extension_registry(actor: Weak<SessionActor>) -> LocalExtensionRegistry {
    let idle_compaction_host = Rc::new(SessionIdleCompactionHost {
        session: actor.clone(),
    });
    let notification_event_sink = Rc::new(SessionNotificationSink { session: actor });
    let mut builder = LocalExtensionRegistryBuilder::new();
    idle_prompt::install(&mut builder, notification_event_sink);
    idle_compact::install(&mut builder, idle_compaction_host);
    builder.build()
}

/// The session's registry with only idle compaction installed, at a test delay.
#[cfg(test)]
pub(super) fn idle_compaction_test_registry(
    actor: Weak<SessionActor>,
    delay: std::time::Duration,
) -> LocalExtensionRegistry {
    let mut builder = LocalExtensionRegistryBuilder::new();
    idle_compact::install_with_delay(
        &mut builder,
        Rc::new(SessionIdleCompactionHost { session: actor }),
        delay,
    );
    builder.build()
}
