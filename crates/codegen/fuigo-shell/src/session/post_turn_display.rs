//! Which sessions have an attached client that displays the post-turn side calls (turn summary, title refresh).
//!
//! Both calls send the whole conversation to the model, so by default they run only while an attached client displays
//! them: one that did not set [`super::POST_TURN_DISPLAY_CAPABILITY`] to `false` at `initialize`.
//! The result is process-wide and keyed by session id (UUIDs), as in [`super::quiesce`]: the agent writes it and the
//! session actor reads it when a turn ends.

use crate::agent::config::{ConfigSource, Resolved};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};

/// When a post-turn side call may run; resolved once at spawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostTurnGate {
    Off,
    /// On by the built-in default or remote settings: only while an attached client displays the result.
    WhenDisplayed,
    /// Turned on explicitly (env, config or requirements).
    Always,
}

impl PostTurnGate {
    pub(crate) fn from_resolved(resolved: &Resolved<bool>) -> Self {
        match (resolved.value, resolved.source) {
            (false, _) => Self::Off,
            (true, ConfigSource::Remote | ConfigSource::Default) => Self::WhenDisplayed,
            (true, _) => Self::Always,
        }
    }

    pub(crate) fn open(self, session_id: &str) -> bool {
        match self {
            Self::Off => false,
            Self::WhenDisplayed => is_displayed(session_id),
            Self::Always => true,
        }
    }
}

/// The leader-minted connection id; `None` for a direct client.
type Connection = Option<u64>;

#[derive(Default)]
struct SessionDisplay {
    attached: HashMap<Connection, bool>,
    /// Kept when the last client leaves: a turn that finishes while its window is away still gets its dashboard line.
    displayed: bool,
}

impl SessionDisplay {
    fn update(&mut self) {
        if !self.attached.is_empty() {
            self.displayed = self.attached.values().any(|declares| *declares);
        }
    }
}

static SESSIONS: LazyLock<Mutex<HashMap<String, SessionDisplay>>> = LazyLock::new(Mutex::default);

fn is_displayed(session_id: &str) -> bool {
    SESSIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(session_id)
        .is_some_and(|s| s.displayed)
}

#[derive(Default)]
struct Client {
    declares: bool,
    sessions: HashSet<String>,
}

/// One agent's connected clients.
#[derive(Default)]
pub(crate) struct DisplayClients(HashMap<Connection, Client>);

impl DisplayClients {
    /// A connection may initialize again (every remote client shares the relay's): the sessions it is attached to follow.
    pub(crate) fn initialized(&mut self, connection: Connection, declares: bool) {
        let client = self.0.entry(connection).or_default();
        client.declares = declares;
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        for session_id in &client.sessions {
            if let Some(session) = sessions.get_mut(session_id) {
                session.attached.insert(connection, declares);
                session.update();
            }
        }
    }

    /// `connection` created, loaded or resumed `session_id`.
    pub(crate) fn attached(&mut self, connection: Connection, session_id: &str) {
        let client = self.0.entry(connection).or_default();
        client.sessions.insert(session_id.to_owned());
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        let session = sessions.entry(session_id.to_owned()).or_default();
        session.attached.insert(connection, client.declares);
        session.update();
    }

    /// `connection` closed `session_id`.
    pub(crate) fn detached(&mut self, connection: Connection, session_id: &str) {
        if let Some(client) = self.0.get_mut(&connection) {
            client.sessions.remove(session_id);
        }
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = sessions.get_mut(session_id) {
            session.attached.remove(&connection);
            session.update();
        }
    }

    /// The session's actor is leaving. A client that comes back loads the session, which attaches it again.
    pub(crate) fn session_ended(&mut self, session_id: &str) {
        for client in self.0.values_mut() {
            client.sessions.remove(session_id);
        }
        SESSIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
    }

    pub(crate) fn gone(&mut self, connection: Connection) {
        let Some(client) = self.0.remove(&connection) else {
            return;
        };
        let mut sessions = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        for session_id in client.sessions {
            if let Some(session) = sessions.get_mut(&session_id) {
                session.attached.remove(&connection);
                session.update();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_value_ignores_the_clients() {
        let gate = |value, source| PostTurnGate::from_resolved(&Resolved::new(value, source));
        for source in [ConfigSource::Remote, ConfigSource::Default] {
            assert_eq!(gate(true, source), PostTurnGate::WhenDisplayed);
        }
        for source in [
            ConfigSource::Requirement,
            ConfigSource::Env,
            ConfigSource::Config,
        ] {
            assert_eq!(gate(true, source), PostTurnGate::Always);
            assert_eq!(gate(false, source), PostTurnGate::Off);
        }
        assert!(!PostTurnGate::WhenDisplayed.open("never-attached"));
        assert!(PostTurnGate::Always.open("never-attached"));
    }

    #[test]
    fn any_attached_client_that_declares_opens_the_gate() {
        let sid = uuid::Uuid::new_v4().to_string();
        let open = || PostTurnGate::WhenDisplayed.open(&sid);
        let mut clients = DisplayClients::default();
        clients.initialized(Some(1), false);
        clients.initialized(Some(2), true);

        clients.attached(Some(1), &sid);
        assert!(!open(), "the only attached client does not declare it");
        clients.attached(Some(2), &sid);
        assert!(open(), "one of the two attached clients declares it");
        clients.attached(Some(1), &sid);
        assert!(open(), "a later undeclared attach does not close it");
        clients.gone(Some(2));
        assert!(!open(), "only the undeclared client is left");
        clients.gone(Some(1));
        assert!(!open());

        clients.initialized(Some(3), true);
        clients.attached(Some(3), &sid);
        assert!(open(), "resumed by a client that declares it");
        clients.gone(Some(3));
        assert!(
            open(),
            "nobody is attached: the last client's answer stands"
        );
        clients.initialized(Some(4), false);
        clients.attached(Some(4), &sid);
        assert!(!open(), "resumed by a client that does not declare it");
    }

    #[test]
    fn a_repeated_initialize_updates_the_sessions_already_attached() {
        let sid = uuid::Uuid::new_v4().to_string();
        let open = || PostTurnGate::WhenDisplayed.open(&sid);
        let mut clients = DisplayClients::default();
        clients.initialized(None, true);
        clients.attached(None, &sid);
        assert!(open());
        clients.initialized(None, false);
        assert!(!open(), "the client no longer declares it");
        clients.initialized(None, true);
        assert!(open(), "the client declares it again");
    }
}
