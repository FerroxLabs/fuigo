//! Push on needs-input (W-REMOTE 3.5, `W-REMOTE-WIRE.md`, lane REM/R5): which interactions this process pushes, to
//! which registrations, and when.
//!
//! - **What.** Every approval, plan review and MCP input request waiting in a top-level session (`ApprovalRequired`),
//!   a waiting question (`Question`), a usage-limit pause (`AgentError`), and with `remote.push =
//!   "needs_input_and_done"` a turn that ran 2 minutes or longer (`TurnComplete`). The encrypted payload is
//!   `{registration_id, kind, link}`, plus the machine label and the session title (at most 60 characters) only with
//!   `remote.push_preview`. Never a prompt, a command, a diff or transcript text.
//! - **To whom.** Registrations in `devices.json` of a pairing that still qualifies (the same check as every verb),
//!   of the signed-in account and its current login generation, whose phone session the relay has not removed, and only
//!   while the link is ready.
//! - **When.** One push per interaction per registration, recorded only on a 2xx. Nothing while the terminal had a key
//!   in the last 60 s, nor to a phone whose page is open and beating (a beat under 45 s old on an open tunnel). Each
//!   check re-runs on the 5 s tick, so a suppressed interaction goes out once the rule lapses, if it is still waiting;
//!   a completion suppressed when it happened is dropped. A failed send is retried on later ticks, at most 3 times; a
//!   404 or 410 drops the registration. When a pushed interaction ends, the phone gets `resolved` for its session once
//!   nothing it was pushed there still waits.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fuigo_shell::phone::PushMode;
use fuigo_shell::phone::devices::PushSub;
use fuigo_shell::phone::push::Sent;
use serde_json::{Value, json};

use super::endpoint::DeviceId;
use crate::app::app_view::AppView;

/// A phone counts as in front of its user this many seconds after its last foreground beat.
const LEASE: u64 = 45;
/// No push while the terminal had a key this many seconds ago or less.
const TYPING: u64 = 60;
/// Sends tried again after a failure.
const RETRIES: u8 = 3;
const TITLE_MAX: usize = 60;
/// A turn this long or longer gets a `TurnComplete` push.
pub(crate) const LONG_TURN: Duration = Duration::from_secs(120);

pub(crate) type Transport =
    Arc<dyn Fn(PushSub, Vec<u8>) -> Pin<Box<dyn Future<Output = Sent> + Send>> + Send + Sync>;

/// The user's push settings and the way out.
pub(crate) struct Settings {
    pub mode: PushMode,
    pub preview: bool,
    pub transport: Transport,
}

impl Settings {
    pub(crate) fn release() -> Self {
        let config = fuigo_shell::phone::RemoteConfig::load();
        let client = fuigo_shell::phone::push::client();
        Self {
            mode: config.push,
            preview: config.push_preview,
            transport: Arc::new(move |push, payload| {
                let client = client.clone();
                Box::pin(async move {
                    match client {
                        Some(client) => {
                            fuigo_shell::phone::push::send(&client, &push, &payload).await
                        }
                        None => Sent::Failed,
                    }
                })
            }),
        }
    }
}

/// A completion for the next check: sent to the registrations not suppressed then, never later.
pub(crate) struct Done {
    /// `TurnComplete` or `TaskComplete`.
    pub kind: &'static str,
    pub key: String,
    pub session: String,
    pub title: String,
}

/// A registration that may get pushes now, with its paired device.
pub(crate) struct Target {
    pub device: DeviceId,
    pub push: PushSub,
}

/// What a check needs to know about this process.
pub(crate) struct Context<'a> {
    /// This machine's id as the phone knows it (base64url of the host key's id).
    pub machine: &'a str,
    pub label: &'a str,
    pub settings: &'a Settings,
    pub now: u64,
    /// The terminal's last key, in unix seconds.
    pub typed: u64,
    /// Devices with an open tunnel now.
    pub open: &'a HashSet<DeviceId>,
}

/// One send to run off the event loop.
pub(crate) struct Job {
    pub registration: String,
    pub key: String,
    pub push: PushSub,
    pub payload: Vec<u8>,
    /// The session of a needs-input push, kept for its `resolved`, or of a `resolved`; `None` for completions.
    pub session: Option<String>,
}

/// Completions kept for a link that is down, or for a registration dropped here but still in the store; the oldest goes
/// first.
pub(crate) const DONE_MAX: usize = 64;

/// A `resolved` job's key: never recorded, never retried.
const RESOLVED: &str = "";

#[derive(Default)]
pub(crate) struct Pushes {
    /// (registration, key) a push service accepted: never sent again.
    sent: HashSet<(String, String)>,
    /// Needs-input pushes a phone was sent, by (registration, key): their session, for `resolved`.
    shown: HashMap<(String, String), String>,
    failed: HashMap<(String, String), u8>,
    running: HashSet<(String, String)>,
    /// (registration, session) with a `resolved` in flight: pushes there wait, as both share the notification tag.
    resolving: HashSet<(String, String)>,
    /// Completions and the registrations already settled for each.
    done: Vec<(Done, HashSet<String>)>,
    /// The last foreground beat of each phone, in unix seconds.
    beats: HashMap<DeviceId, u64>,
    /// Registrations dropped here (404 or 410, or retired by the phone where the store could not be written).
    gone: HashSet<String>,
    /// Per session: a usage-limit pause showing at the last check, and how many there were.
    limits: HashMap<String, (bool, u64)>,
}

/// A pending interaction of a top-level session.
struct Ask {
    key: String,
    kind: &'static str,
    session: String,
    title: String,
}

impl Pushes {
    /// `presence{foreground}`, or `None` when the phone's tunnel opened or closed: a beat never outlives its socket.
    pub(crate) fn beat(&mut self, device: DeviceId, at: Option<u64>) {
        match at {
            Some(at) => self.beats.insert(device, at),
            None => self.beats.remove(&device),
        };
    }

    /// Completions not yet settled for every registration.
    #[cfg(test)]
    pub(crate) fn completions(&self) -> usize {
        self.done.len()
    }

    /// Another login (or none): its completions go to nobody.
    pub(crate) fn forget_completions(&mut self) {
        self.done.clear();
    }

    pub(crate) fn drop_registration(&mut self, registration: &str) {
        self.gone.insert(registration.to_owned());
    }

    /// A fresh registration may get pushes even if this process dropped the id before.
    pub(crate) fn registered(&mut self, registration: &str) {
        self.gone.remove(registration);
    }

    /// The sends due now. `retry`: also try failed sends again (the 5 s tick).
    pub(crate) fn check(
        &mut self,
        app: &AppView,
        done: Vec<Done>,
        targets: &[Target],
        cx: &Context,
        retry: bool,
    ) -> Vec<Job> {
        let mode = cx.settings.mode;
        if mode == PushMode::NeedsInputAndDone {
            self.done
                .extend(done.into_iter().map(|done| (done, HashSet::new())));
            let over = self.done.len().saturating_sub(DONE_MAX);
            self.done.drain(..over);
        } else {
            // Push no longer allows completions: those still queued (retrying, unsettled) go to nobody.
            self.done.clear();
        }
        // Read even with push off: `resolved` must still see what waits (`push` can change while Remote runs).
        let asks = self.asks(app);
        let waiting: HashSet<&str> = asks.iter().map(|ask| ask.key.as_str()).collect();
        let asking: HashSet<&str> = asks.iter().map(|ask| ask.session.as_str()).collect();
        let mut jobs = Vec::new();

        // `resolved` for a session once nothing there waits: while something does, its push replaces the shown one
        // (same tag), and a `resolved` racing it could close it.
        let ended: Vec<(String, String)> = self
            .shown
            .iter()
            .filter(|((_, key), session)| {
                !waiting.contains(key.as_str()) && !asking.contains(session.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut cleared = HashSet::new();
        for key in ended {
            if let Some(session) = self.shown.remove(&key) {
                cleared.insert((key.0, session));
            }
        }
        cleared.retain(|(registration, session)| {
            !self
                .shown
                .iter()
                .any(|((other, _), shown)| other == registration && shown == session)
        });
        for (registration, session) in cleared {
            if let Some(target) = targets
                .iter()
                .find(|target| target.push.registration_id == registration)
            {
                jobs.push(job(
                    target,
                    RESOLVED,
                    "resolved",
                    &session,
                    "",
                    Some(&session),
                    cx,
                ));
                self.resolving.insert((registration, session));
            }
        }

        let typing = cx.now < cx.typed.saturating_add(TYPING);
        let Self {
            sent,
            failed,
            running,
            resolving,
            done: completions,
            beats,
            gone,
            ..
        } = self;
        let mut offer = |target: &Target, key: &str, session: &str, job: &dyn Fn() -> Job| {
            let id = (target.push.registration_id.clone(), key.to_owned());
            let failures = failed.get(&id).copied().unwrap_or(0);
            if sent.contains(&id)
                || running.contains(&id)
                || resolving.contains(&(id.0.clone(), session.to_owned()))
                || failures > RETRIES
                || (failures > 0 && !retry)
            {
                return;
            }
            running.insert(id);
            jobs.push(job());
        };
        for target in targets {
            let registration = &target.push.registration_id;
            if gone.contains(registration) {
                continue;
            }
            let watching = cx.open.contains(&target.device)
                && beats
                    .get(&target.device)
                    .is_some_and(|beat| cx.now < beat.saturating_add(LEASE));
            let quiet = !typing && !watching;
            for (done, settled) in completions.iter_mut() {
                let id = (registration.clone(), done.key.clone());
                // Suppressed now: this completion never goes to this registration.
                if !quiet || sent.contains(&id) || failed.get(&id).is_some_and(|n| *n > RETRIES) {
                    settled.insert(registration.clone());
                } else if !settled.contains(registration) {
                    offer(target, &done.key, &done.session, &|| {
                        job(
                            target,
                            &done.key,
                            done.kind,
                            &done.session,
                            &done.title,
                            None,
                            cx,
                        )
                    });
                }
            }
            if quiet && mode != PushMode::Off {
                for ask in &asks {
                    offer(target, &ask.key, &ask.session, &|| {
                        job(
                            target,
                            &ask.key,
                            ask.kind,
                            &ask.session,
                            &ask.title,
                            Some(&ask.session),
                            cx,
                        )
                    });
                }
            }
        }
        completions.retain(|(_, settled)| {
            !targets
                .iter()
                .all(|target| settled.contains(&target.push.registration_id))
        });
        // Interaction ids are never reused: once an interaction is over, its records go too.
        let live = |key: &String| {
            waiting.contains(key.as_str()) || completions.iter().any(|(done, _)| done.key == *key)
        };
        sent.retain(|(_, key)| live(key));
        failed.retain(|(_, key), _| live(key));
        jobs
    }

    /// A send finished. `Some(registration)` when the push service says it is gone: drop it from the store too.
    pub(crate) fn finished(
        &mut self,
        registration: String,
        key: String,
        session: Option<String>,
        sent: Sent,
    ) -> Option<String> {
        let id = (registration, key);
        self.running.remove(&id);
        if id.1 == RESOLVED
            && let Some(session) = &session
        {
            self.resolving.remove(&(id.0.clone(), session.clone()));
        }
        match sent {
            Sent::Gone => {
                self.gone.insert(id.0.clone());
                self.shown
                    .retain(|(registration, _), _| *registration != id.0);
                return Some(id.0);
            }
            _ if id.1 == RESOLVED => {}
            Sent::Delivered => {
                if let Some(session) = session {
                    self.shown.insert(id.clone(), session);
                }
                self.sent.insert(id);
            }
            Sent::Failed => *self.failed.entry(id).or_default() += 1,
        }
        None
    }

    /// The interactions waiting in this pager's top-level sessions.
    fn asks(&mut self, app: &AppView) -> Vec<Ask> {
        let mut asks = Vec::new();
        let mut seen = HashSet::new();
        for agent in app.agents.values() {
            let Some(session) = agent.session.session_id.as_ref().map(|id| id.0.to_string()) else {
                continue;
            };
            if agent.load_failed {
                continue;
            }
            let title = title(agent.generated_session_title.as_deref());
            // Keys carry the session: a local card's id (a usage-limit question) can be the same in two sessions.
            let mut ask = |id: String, kind: &'static str| {
                asks.push(Ask {
                    key: format!("{session}/{id}"),
                    kind,
                    session: session.clone(),
                    title: title.clone(),
                })
            };
            for request in &agent.permission_queue {
                ask(
                    request.request.request.tool_call.tool_call_id.0.to_string(),
                    "ApprovalRequired",
                );
            }
            if let Some(question) = &agent.question_view {
                ask(question.tool_call_id.clone(), "Question");
            }
            if let Some(elicitation) = &agent.elicitation_view {
                ask(elicitation.tool_call_id.clone(), "ApprovalRequired");
            }
            if let Some(plan) = &agent.plan_approval_view {
                ask(plan.tool_call_id.clone(), "ApprovalRequired");
            }
            // A limit prompt has no id of its own: each time one appears it is a new event.
            let limit = self.limits.entry(session.clone()).or_default();
            if agent.limit_prompt.is_some() {
                if !limit.0 {
                    *limit = (true, limit.1 + 1);
                }
                ask(format!("limit/{}", limit.1), "AgentError");
            } else {
                limit.0 = false;
            }
            seen.insert(session);
        }
        self.limits.retain(|session, _| seen.contains(session));
        asks
    }
}

fn job(
    target: &Target,
    key: &str,
    kind: &str,
    session: &str,
    title: &str,
    shown: Option<&str>,
    cx: &Context,
) -> Job {
    let registration = &target.push.registration_id;
    let mut body = json!({
        "registration_id": registration,
        "kind": kind,
        "link": link(cx.machine, session),
    });
    if cx.settings.preview && kind != "resolved" {
        if !cx.label.contains('\u{feff}') {
            body["machine"] = Value::from(cx.label);
        }
        if !title.is_empty() {
            body["title"] = Value::from(title);
        }
    }
    Job {
        registration: registration.clone(),
        key: key.to_owned(),
        push: target.push.clone(),
        payload: body.to_string().into_bytes(),
        session: shown.map(str::to_owned),
    }
}

/// The same-origin deep link `/#m=<machine>&s=<session>`, the session percent-encoded with uppercase triplets except
/// ASCII letters, digits and `-._~` (`W-REMOTE-WIRE.md`).
pub(crate) fn link(machine: &str, session: &str) -> String {
    let mut out = format!("/#m={machine}&s=");
    for byte in session.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The session title a phone may show: no control characters, at most 60 characters.
pub(crate) fn title(raw: Option<&str>) -> String {
    raw.unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(TITLE_MAX)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// A push message from a phone. Every other op goes to the endpoint.
pub(crate) enum Op {
    Presence(bool),
    Register(Registration),
    Unregister(String),
}

pub(crate) struct Registration {
    pub registration_id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub vapid_private: String,
}

/// `None` when `message` is not a push op; otherwise the op, or `invalid` for a missing, extra or malformed field.
pub(crate) fn op(message: &[u8]) -> Option<Result<Op, &'static str>> {
    let Ok(Value::Object(mut object)) = serde_json::from_slice::<Value>(message) else {
        return None;
    };
    let name = object.get("op")?.as_str()?.to_owned();
    if !matches!(
        name.as_str(),
        "presence" | "push_register" | "push_unregister"
    ) {
        return None;
    }
    object.remove("op");
    let mut string = |field: &str| match object.remove(field) {
        Some(Value::String(text)) => Ok(text),
        _ => Err("invalid"),
    };
    let parsed = match name.as_str() {
        "presence" => match object.remove("foreground") {
            Some(Value::Bool(foreground)) => Ok(Op::Presence(foreground)),
            _ => Err("invalid"),
        },
        "push_unregister" => string("registration_id").and_then(|id| {
            registration_id(&id)?;
            Ok(Op::Unregister(id))
        }),
        _ => (|| {
            let registration = Registration {
                registration_id: string("registration_id")?,
                endpoint: string("endpoint")?,
                p256dh: string("p256dh")?,
                auth: string("auth")?,
                vapid_private: string("vapid_private")?,
            };
            registration_id(&registration.registration_id)?;
            let valid = fuigo_shell::phone::push::endpoint(&registration.endpoint).is_some()
                && fuigo_shell::phone::push::keys_valid(
                    &registration.p256dh,
                    &registration.auth,
                    &registration.vapid_private,
                );
            if valid {
                Ok(Op::Register(registration))
            } else {
                Err("invalid")
            }
        })(),
    };
    Some(if object.is_empty() {
        parsed
    } else {
        Err("invalid")
    })
}

fn registration_id(id: &str) -> Result<(), &'static str> {
    match URL_SAFE_NO_PAD.decode(id) {
        Ok(bytes) if bytes.len() == 16 => Ok(()),
        _ => Err("invalid"),
    }
}
