//! Decrypted phone messages to the dashboard's shared cores (W-REMOTE 3.4, `W-REMOTE-WIRE.md` "Transport and
//! messages"). **Default deny**: an unknown `op`, an unknown field or a wrong type answers `err` and changes nothing.
//! The phone never reaches files, terminals, MCP, plugins, configuration, permission modes or a persistent grant;
//! it answers only `allow_once` and `reject_once`, only the front request and only one it was shown in full.

use std::collections::{HashMap, VecDeque};

use agent_client_protocol as acp;
use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::app::actions::Effect;
use crate::app::agent::AgentId;
use crate::app::app_view::AppView;

/// A paired phone, by its device id (the first 16 bytes of SHA-256 of its static key).
pub(crate) type DeviceId = [u8; 16];

/// The full diff a phone may approve; a longer one is shown cut and its Allow refused ("Answer in the terminal").
pub(crate) const DIFF_CAP: usize = 256 * 1024;
/// The longest `detail` a phone is shown; a request with more is answered in the terminal only, so a card
/// always fits one tunnel message.
pub(crate) const DETAIL_CAP: usize = 64 * 1024;
const PROMPT_IDS: usize = 256;
const IMAGE_MAX: usize = 5 * 1024 * 1024;
const IMAGES_MAX: usize = 8 * 1024 * 1024;
const ALWAYS_APPROVE_OPTION_ID: &str = "enable-always-approve";
/// Disk peeks of other processes' rows one phone may have running at once.
const REMOTE_PEEKS: usize = 2;
/// Finished disk peeks waiting to be sent, over all phones.
const REMOTE_DONE: usize = 32;

/// Checked before every message: a revoked, blocked or signed-out device, or Remote turned off, runs no verb.
pub(crate) trait Gate {
    fn allows(&mut self, device: &DeviceId) -> bool;
}

/// The production gate: Remote on for this process and in the feature registry, the same account signed in, and a
/// pairing that still qualifies in `devices.json` at the relay's current pairing counter (observed by the link), reread
/// whenever the file changed: a revoke in another process counts at the next message, with no watch event.
pub(crate) struct StoreGate {
    sub: uuid::Uuid,
    store: fuigo_shell::phone::devices::DeviceStore,
    counters: fuigo_shell::phone::devices::PairingCounters,
    host: fuigo_shell::phone::keys::StaticKey,
    /// Remote turned on and `sub` still signed in, asked on every message.
    live: Box<dyn Fn(uuid::Uuid) -> bool + Send>,
    /// `/remote off` for this process.
    pub(crate) on: bool,
}

impl StoreGate {
    pub(crate) fn new(
        fuigo_home: &std::path::Path,
        sub: uuid::Uuid,
        counter: u64,
        live: Box<dyn Fn(uuid::Uuid) -> bool + Send>,
    ) -> std::io::Result<Self> {
        let host = fuigo_shell::phone::keys::StaticKey::read(fuigo_home)?;
        let store = fuigo_shell::phone::devices::DeviceStore::new(fuigo_home);
        let mut counters = fuigo_shell::phone::devices::PairingCounters::default();
        // A fresh set: this is always the first observation for `sub`.
        let _ = counters.observe(sub, counter);
        Ok(Self {
            sub,
            store,
            counters,
            host,
            live,
            on: true,
        })
    }

    /// The gate of a running pager: the feature registry (off by default, a requirements pin wins) and the saved
    /// Members login, both read again for every message.
    pub(crate) fn production(
        fuigo_home: &std::path::Path,
        sub: uuid::Uuid,
        counter: u64,
        account: std::sync::Arc<dyn super::remote::Account>,
    ) -> std::io::Result<Self> {
        Self::new(
            fuigo_home,
            sub,
            counter,
            Box::new(move |sub| account.live(sub)),
        )
    }
}

impl StoreGate {
    pub(crate) fn sub(&self) -> uuid::Uuid {
        self.sub
    }

    /// The push registrations that may get a push now (W-REMOTE 3.5): Remote on and the account signed in, each row's
    /// pairing still qualifying as for a verb, registered by this account at `generation`, for a phone session the
    /// relay has not removed. The endpoint is checked again at send.
    pub(crate) fn push_targets(
        &mut self,
        generation: u64,
        blocked: &[[u8; 32]],
    ) -> Vec<super::push::Target> {
        if !self.on || !(self.live)(self.sub) {
            return Vec::new();
        }
        let blocked: Vec<String> = blocked
            .iter()
            .map(|hash| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash))
            .collect();
        let rows: Vec<(DeviceId, fuigo_shell::phone::devices::PushSub)> = self
            .store
            .devices()
            .iter()
            .filter_map(|row| {
                Some((
                    fuigo_shell::phone::keys::key_id(&row.x25519_pub),
                    row.push.clone()?,
                ))
            })
            .collect();
        rows.into_iter()
            .filter(|(device, push)| {
                push.sub == self.sub
                    && push.login_generation == generation
                    && !blocked.contains(&push.session_hash)
                    && self
                        .store
                        .paired_key(self.sub, device, &self.counters, &self.host)
                        .is_some()
            })
            .map(|(device, push)| super::push::Target { device, push })
            .collect()
    }
}

impl Gate for StoreGate {
    fn allows(&mut self, device: &DeviceId) -> bool {
        self.on
            && (self.live)(self.sub)
            && self
                .store
                .paired_key(self.sub, device, &self.counters, &self.host)
                .is_some()
    }
}

/// The KK1 lookup of the host tunnels: the same checks as every verb. Remote off or signed out answers nothing; an
/// unknown, revoked or no longer qualifying device is told to pair again.
impl fuigo_shell::phone::tunnel::Keys for StoreGate {
    fn kk_key(&mut self, device: &DeviceId) -> fuigo_shell::phone::tunnel::KnownDevice {
        use fuigo_shell::phone::tunnel::KnownDevice;
        if !self.on || !(self.live)(self.sub) {
            return KnownDevice::Closed;
        }
        match self
            .store
            .paired_key(self.sub, device, &self.counters, &self.host)
        {
            Some(key) => KnownDevice::Paired(key),
            None => KnownDevice::Unknown,
        }
    }
}

/// What one message produced: replies for the phone (machine to phone objects) and effects for the event loop.
#[derive(Default)]
pub(crate) struct Handled {
    pub replies: Vec<Value>,
    pub effects: Vec<Effect>,
}

impl Handled {
    fn reply(value: Value) -> Self {
        Self {
            replies: vec![value],
            effects: Vec::new(),
        }
    }
}

fn err(code: &str) -> Value {
    json!({ "op": "err", "code": code })
}

/// A pending interaction as the phone sees it, built the same way for `pending` and for checking an `answer`.
pub(crate) struct Card {
    pub session: String,
    pub tool_call_id: String,
    pub kind: &'static str,
    pub title: String,
    pub detail: String,
    /// The full diff; the phone receives at most [`DIFF_CAP`] bytes of it.
    pub diff: String,
    /// Every offered option in its original order, as (id, ACP kind, label).
    pub offered: Vec<(String, acp::PermissionOptionKind, String)>,
}

impl Card {
    pub(crate) fn truncated(&self) -> bool {
        self.diff.len() > DIFF_CAP
    }

    /// Too long to show whole on the phone: answered in the terminal only.
    pub(crate) fn terminal_only(&self) -> bool {
        self.detail.len() > DETAIL_CAP
    }

    pub(crate) fn digest(&self) -> [u8; 32] {
        fuigo_shell::phone::wire::answer_digest(
            &self.session,
            &self.tool_call_id,
            &self.title,
            &self.detail,
            &self.diff,
            self.offered.iter().map(|(id, _, _)| id.as_str()),
        )
    }

    /// The options a phone may choose: `allow_once` and `reject_once` only, never the always-approve switch.
    pub(crate) fn phone_options(&self) -> impl Iterator<Item = (&str, &'static str, &str)> {
        self.offered.iter().filter_map(|(id, kind, label)| {
            let kind = match kind {
                acp::PermissionOptionKind::AllowOnce if self.kind == "question" => "option",
                acp::PermissionOptionKind::AllowOnce => "allow_once",
                acp::PermissionOptionKind::RejectOnce => "reject_once",
                _ => return None,
            };
            (id != ALWAYS_APPROVE_OPTION_ID).then_some((id.as_str(), kind, label.as_str()))
        })
    }

    /// The wire `pending` object: the diff cut at a character boundary below [`DIFF_CAP`].
    pub(crate) fn pending(&self) -> Value {
        let mut end = self.diff.len().min(DIFF_CAP);
        while !self.diff.is_char_boundary(end) {
            end -= 1;
        }
        let options: Vec<Value> = self
            .phone_options()
            .map(|(id, kind, label)| json!({ "id": id, "kind": kind, "label": label }))
            .collect();
        json!({
            "op": "pending",
            "session": self.session,
            "tool_call_id": self.tool_call_id,
            "kind": self.kind,
            "title": self.title,
            "detail": self.detail,
            "diff": &self.diff[..end],
            "truncated": self.truncated(),
            "options": options,
            "digest": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.digest()),
        })
    }
}

/// The card of a queued permission request of the top-level session `session`: the command line and target paths in
/// `detail`, every file change in `diff`.
pub(crate) fn permission_card(
    session: &str,
    perm: &crate::views::permission_view::PermissionViewState,
) -> Card {
    let call = &perm.request.request.tool_call;
    if perm
        .request
        .request
        .meta
        .as_ref()
        .is_some_and(|m| m.get("fuigo/screen") == Some(&Value::Bool(true)))
    {
        return super::mirror::terminal_card(
            session,
            &call.tool_call_id.0,
            "Answer the screen question in the terminal",
        );
    }
    let fields = &call.fields;
    // The subagent's label first and the auto-review reason last, as the terminal's card shows them (review note 3).
    let mut detail = perm.subagent_label.clone().unwrap_or_default();
    let mut line = |text: &str| {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(text);
    };
    for description in &perm.description {
        line(description);
    }
    match (&perm.bash_command_raw, &fields.raw_input) {
        (Some(command), _) => line(command),
        (None, Some(input)) => line(&input.to_string()),
        (None, None) => {}
    }
    for location in fields.locations.iter().flatten() {
        line(&location.path.display().to_string());
    }
    if let Some(reason) = &perm.auto_review {
        line(&format!("Auto-review: {reason}"));
    }
    let mut diff = String::new();
    for content in fields.content.iter().flatten() {
        if let acp::ToolCallContent::Diff(change) = content {
            let path = change.path.display();
            diff.push_str(&format!("--- {path}\n+++ {path}\n"));
            for old in change.old_text.iter().flat_map(|text| text.lines()) {
                diff.push('-');
                diff.push_str(old);
                diff.push('\n');
            }
            for new in change.new_text.lines() {
                diff.push('+');
                diff.push_str(new);
                diff.push('\n');
            }
        }
    }
    Card {
        session: session.to_owned(),
        tool_call_id: call.tool_call_id.0.to_string(),
        kind: "permission",
        title: perm.title.clone(),
        detail,
        diff,
        offered: perm
            .options
            .iter()
            .map(|option| {
                (
                    option.option_id.0.to_string(),
                    option.kind,
                    option.name.clone(),
                )
            })
            .collect(),
    }
}

/// `peek` of a row of another process: read from that session's file off the UI thread (F1's `remote_tail`), at most
/// [`REMOTE_PEEKS`] per phone at a time. A reply is sent only to the phone that asked, only while its tunnel lasts.
#[derive(Default)]
pub(crate) struct RemotePeeks {
    next: u64,
    in_flight: HashMap<DeviceId, Vec<u64>>,
    done: VecDeque<(DeviceId, Value)>,
}

impl RemotePeeks {
    fn start(&mut self, device: &DeviceId) -> Option<u64> {
        let tickets = self.in_flight.entry(*device).or_default();
        if tickets.len() >= REMOTE_PEEKS {
            return None;
        }
        self.next += 1;
        tickets.push(self.next);
        Some(self.next)
    }

    /// A disk read ended; its reply waits for the phone's next `outgoing`, unless the phone was lost meanwhile.
    pub(crate) fn finish(&mut self, device: &DeviceId, ticket: u64, reply: Value) {
        let Some(tickets) = self.in_flight.get_mut(device) else {
            return;
        };
        let Some(at) = tickets.iter().position(|t| *t == ticket) else {
            return;
        };
        tickets.remove(at);
        if tickets.is_empty() {
            self.in_flight.remove(device);
        }
        if self.done.len() >= REMOTE_DONE {
            self.done.pop_front();
        }
        self.done.push_back((*device, reply));
    }

    fn take(&mut self, device: &DeviceId, room: usize) -> Vec<Value> {
        let mut taken = Vec::new();
        self.done.retain(|(owner, reply)| {
            if owner == device && taken.len() < room {
                taken.push(reply.clone());
                false
            } else {
                true
            }
        });
        taken
    }

    fn forget(&mut self, device: &DeviceId) {
        self.in_flight.remove(device);
        self.done.retain(|(owner, _)| owner != device);
    }
}

/// Per-device memory of the last 256 prompt ids and their answers, kept across reconnects for this process.
#[derive(Default)]
struct PromptIds {
    order: VecDeque<String>,
    answers: HashMap<String, Value>,
}

impl PromptIds {
    fn remember(&mut self, id: String, answer: Value) {
        if self.order.len() == PROMPT_IDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.answers.remove(&oldest);
        }
        self.order.push_back(id.clone());
        self.answers.insert(id, answer);
    }
}

#[derive(Default)]
pub(crate) struct Endpoint {
    prompt_ids: HashMap<DeviceId, PromptIds>,
    mirror: super::mirror::Mirror,
}

/// The decoded fields of one message; anything not named for its `op` is refused.
struct Fields(Map<String, Value>);

impl Fields {
    fn take(&mut self, name: &str) -> Option<Value> {
        self.0.remove(name)
    }

    fn string(&mut self, name: &str) -> Result<String, &'static str> {
        match self.take(name) {
            Some(Value::String(text)) => Ok(text),
            _ => Err("invalid"),
        }
    }

    fn done(self) -> Result<(), &'static str> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("invalid")
        }
    }
}

impl Endpoint {
    /// One decrypted message from `device`. The gate is asked first, every time.
    pub(crate) fn handle(
        &mut self,
        app: &mut AppView,
        device: &DeviceId,
        gate: &mut dyn Gate,
        message: &[u8],
    ) -> Handled {
        if !gate.allows(device) {
            return Handled::reply(err("denied"));
        }
        let Ok(Value::Object(mut object)) = serde_json::from_slice::<Value>(message) else {
            return Handled::reply(err("invalid"));
        };
        let Some(Value::String(op)) = object.remove("op") else {
            return Handled::reply(err("invalid"));
        };
        let fields = Fields(object);
        // A plan under review belongs to the terminal. While one is open, or parked behind another dialog, in
        // the session a message names, the phone only reads; any other op is refused before it touches anything (an
        // idle session's prompt would start a turn whose end closes the review, drops its notes and asks for a revise).
        if !matches!(op.as_str(), "list" | "peek" | "subscribe" | "unsubscribe")
            && under_review(app, &fields)
        {
            return Handled::reply(match fields.0.get("client_msg_id") {
                // A prompt's answer carries its id; a repeat of one queued before the review opened keeps its answer.
                Some(Value::String(id)) if op == "prompt" => self
                    .prompt_ids
                    .get(device)
                    .and_then(|ids| ids.answers.get(id))
                    .cloned()
                    .unwrap_or_else(
                        || json!({ "op": "err", "code": "denied", "client_msg_id": id }),
                    ),
                _ => err("denied"),
            });
        }
        let result = match op.as_str() {
            "list" => fields.done().map(|()| Handled::reply(rows(app))),
            "prompt" => self.prompt(app, device, fields),
            "cancel" => session_verb(app, fields, crate::app::cancel_session),
            "stop" => session_verb(app, fields, |app, id| {
                crate::app::stop_session(app, id).unwrap_or_default()
            }),
            "answer" => answer(app, fields),
            "new" => new_session(app, fields),
            "peek" => peek(app, device, fields),
            "subscribe" => self.subscribe(app, device, fields),
            "unsubscribe" => fields_session(fields).map(|session| {
                self.mirror.unsubscribe(device, &session);
                Handled::default()
            }),
            // Push and presence ops are taken by Remote before this (`super::push::op`).
            _ => return Handled::reply(err("unsupported")),
        };
        result.unwrap_or_else(|code| Handled::reply(err(code)))
    }

    /// Queue what changed in the sessions `device` follows and take at most `room` messages of its queue (the room
    /// left in the link's send channel), after the same gate as every verb: a phone that is no longer allowed gets
    /// nothing, and its subscriptions end. What does not fit waits, up to the mirror's bound.
    pub(crate) fn outgoing(
        &mut self,
        app: &mut AppView,
        device: &DeviceId,
        gate: &mut dyn Gate,
        room: usize,
    ) -> Vec<Value> {
        if !gate.allows(device) {
            self.lost(app, device);
            return Vec::new();
        }
        let mut sent = app.phone_peeks.take(device, room);
        let app = &*app;
        self.mirror.poll(device, |session| {
            top_level(app, session).and_then(|id| app.agents.get(&id))
        });
        sent.extend(self.mirror.drain(device, room - sent.len()));
        sent
    }

    /// The tunnel to `device` ended: its subscriptions and disk peeks end with it (prompt ids are kept across
    /// reconnects).
    pub(crate) fn lost(&mut self, app: &mut AppView, device: &DeviceId) {
        self.mirror.forget(device);
        app.phone_peeks.forget(device);
    }

    fn subscribe(
        &mut self,
        app: &AppView,
        device: &DeviceId,
        fields: Fields,
    ) -> Result<Handled, &'static str> {
        let session = fields_session(fields)?;
        let agent = top_level(app, &session)
            .and_then(|id| app.agents.get(&id))
            .ok_or("invalid")?;
        Ok(Handled {
            replies: self.mirror.subscribe(device, &session, agent)?,
            effects: Vec::new(),
        })
    }

    fn prompt(
        &mut self,
        app: &mut AppView,
        device: &DeviceId,
        mut fields: Fields,
    ) -> Result<Handled, &'static str> {
        let session = fields.string("session")?;
        let text = fields.string("text")?;
        let client_msg_id = fields.string("client_msg_id")?;
        let images = fields.take("images");
        fields.done()?;
        if client_msg_id.is_empty() || client_msg_id.len() > 64 {
            return Err("invalid");
        }
        let ids = self.prompt_ids.entry(*device).or_default();
        // A repeat gets the original answer and is never queued again.
        if let Some(answer) = ids.answers.get(&client_msg_id) {
            return Ok(Handled::reply(answer.clone()));
        }
        let outcome = queue_prompt(app, &session, text, images);
        let (answer, effects) = match outcome {
            Ok(effects) => (
                json!({ "op": "ack", "client_msg_id": client_msg_id }),
                effects,
            ),
            Err(code) => (
                json!({ "op": "err", "code": code, "client_msg_id": client_msg_id }),
                Vec::new(),
            ),
        };
        ids.remember(client_msg_id, answer.clone());
        Ok(Handled {
            replies: vec![answer],
            effects,
        })
    }
}

/// A phone prompt is a user prompt of a top-level session and nothing else: slash commands, `!` lines and the exit word
/// run in the terminal only and are refused before anything is queued.
fn queue_prompt(
    app: &mut AppView,
    session: &str,
    text: String,
    images: Option<Value>,
) -> Result<Vec<Effect>, &'static str> {
    let id = top_level(app, session).ok_or("invalid")?;
    if crate::app::runs_locally(&text) || text.trim_start().starts_with('!') {
        return Err("slash");
    }
    let images = decode_images(images)?;
    if text.trim().is_empty() && images.is_empty() {
        return Err("invalid");
    }
    crate::app::keep_session_a_phone_used(app, id);
    crate::app::enqueue_user_prompt(app, id, text.into(), images, Vec::new()).ok_or("invalid")
}

/// A top-level session of this pager, by its ACP session id.
fn top_level(app: &AppView, session: &str) -> Option<AgentId> {
    app.agents.iter().find_map(|(id, agent)| {
        (agent.session.session_id.as_ref()?.0.as_ref() == session && !agent.load_failed)
            .then_some(*id)
    })
}

/// A plan review is open, or parked behind another dialog, in the top-level session the message names (`session`, or
/// `new`'s `source_session`).
fn under_review(app: &AppView, fields: &Fields) -> bool {
    ["session", "source_session"]
        .into_iter()
        .filter_map(|name| top_level(app, fields.0.get(name)?.as_str()?))
        .filter_map(|id| app.agents.get(&id))
        .any(|agent| agent.plan_approval_view.is_some() || agent.parked_plan_request.is_some())
}

fn fields_session(mut fields: Fields) -> Result<String, &'static str> {
    let session = fields.string("session")?;
    fields.done()?;
    Ok(session)
}

/// `peek` of a session of this pager, or view-only of a row another process lists in the roster right now: that one is
/// read from disk off the UI thread (its last 40 items, no older page). Only a session id the roster lists is read,
/// with the roster's own directory; nothing the phone names is ever used as a path.
fn peek(app: &mut AppView, device: &DeviceId, mut fields: Fields) -> Result<Handled, &'static str> {
    let session = fields.string("session")?;
    let before = match fields.take("before") {
        None => None,
        Some(Value::String(before)) => Some(before),
        Some(_) => return Err("invalid"),
    };
    fields.done()?;
    if let Some(agent) = top_level(app, &session).and_then(|id| app.agents.get(&id)) {
        return super::mirror::peek(agent, &session, before.as_deref()).map(Handled::reply);
    }
    let row = app
        .leader_roster
        .iter()
        .find(|row| row.session_id == session)
        .ok_or("invalid")?;
    if before.is_some() {
        return Ok(Handled::reply(super::mirror::remote_transcript(
            &session,
            Vec::new(),
        )));
    }
    let (session, cwd) = (row.session_id.clone(), row.cwd.clone());
    let ticket = app.phone_peeks.start(device).ok_or("too_large")?;
    Ok(Handled {
        replies: Vec::new(),
        effects: vec![Effect::PhonePeek {
            device: *device,
            ticket,
            session,
            cwd,
        }],
    })
}

fn session_verb(
    app: &mut AppView,
    mut fields: Fields,
    run: impl FnOnce(&mut AppView, AgentId) -> Vec<Effect>,
) -> Result<Handled, &'static str> {
    let session = fields.string("session")?;
    fields.done()?;
    let id = top_level(app, &session).ok_or("invalid")?;
    Ok(Handled {
        replies: Vec::new(),
        effects: run(app, id),
    })
}

fn new_session(app: &mut AppView, mut fields: Fields) -> Result<Handled, &'static str> {
    let source = fields.string("source_session")?;
    fields.done()?;
    let source = top_level(app, &source).ok_or("invalid")?;
    crate::app::keep_session_a_phone_used(app, source);
    let (_, effects) = crate::app::create_session_from(app, source).ok_or("invalid")?;
    Ok(Handled {
        replies: vec![rows(app)],
        effects,
    })
}

/// `answer` for the front permission request or a single open question. Anything stale is dropped with `stale`.
fn answer(app: &mut AppView, mut fields: Fields) -> Result<Handled, &'static str> {
    let session = fields.string("session")?;
    let tool_call_id = fields.string("tool_call_id")?;
    let digest = fields.string("digest")?;
    let choice = match fields.take("choice") {
        Some(Value::Object(choice)) => choice,
        _ => return Err("invalid"),
    };
    fields.done()?;
    let digest: [u8; 32] = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(digest)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("invalid")?;
    let id = top_level(app, &session).ok_or("stale")?;
    let agent = app.agents.get_mut(&id).ok_or("stale")?;
    // A subagent's request waits in its parent's queue and is answered through the parent row (W-REMOTE-02).
    if let Some(front) = agent.permission_queue.front() {
        let card = permission_card(&session, front);
        if card.tool_call_id != tool_call_id || card.digest() != digest {
            return Err("stale");
        }
        if card.terminal_only() {
            return Err("denied");
        }
        let chosen = match (choice.get("id"), choice.len()) {
            (Some(Value::String(chosen)), 1) => chosen.clone(),
            _ => return Err("invalid"),
        };
        // Only the two once-only kinds, never the always-approve switch or a persistent grant, checked before the
        // selection meta is built; an Allow needs the whole diff on the phone.
        let Some((_, kind, _)) = card.phone_options().find(|(id, _, _)| *id == chosen) else {
            return Err("denied");
        };
        if kind == "allow_once" && card.truncated() {
            return Err("denied");
        }
        let option = acp::PermissionOptionId::new(std::sync::Arc::from(chosen.as_str()));
        crate::app::keep_session_a_phone_used(app, id);
        let agent = app.agents.get_mut(&id).ok_or("stale")?;
        if !crate::app::answer_front_permission(agent, option) {
            return Err("stale");
        }
        return Ok(Handled::default());
    }
    let Some(question) = agent.question_view.as_ref() else {
        return Err("stale");
    };
    let card = question_card(&session, question).ok_or("denied")?;
    if card.tool_call_id != tool_call_id || card.digest() != digest {
        return Err("stale");
    }
    if card.terminal_only() {
        return Err("denied");
    }
    let (option, freeform) = match (choice.get("id"), choice.get("text"), choice.len()) {
        (Some(Value::String(chosen)), None, 1) => {
            let index = card
                .offered
                .iter()
                .position(|(id, _, _)| id == chosen)
                .ok_or("invalid")?;
            (Some(index), String::new())
        }
        (None, Some(Value::String(text)), 1) if !text.trim().is_empty() => (None, text.clone()),
        _ => return Err("invalid"),
    };
    crate::app::keep_session_a_phone_used(app, id);
    let agent = app.agents.get_mut(&id).ok_or("stale")?;
    match agent.dashboard_answer_question(option, freeform) {
        crate::app::agent_view::PeekAnswerOutcome::Submitted => Ok(Handled::default()),
        _ => Err("stale"),
    }
}

/// A single question with listed options or free text; a multi-question ask or a local question stays in the terminal.
pub(crate) fn question_card(
    session: &str,
    question: &crate::views::question_view::QuestionViewState,
) -> Option<Card> {
    let [only] = question.questions.as_slice() else {
        return None;
    };
    if question.local_kind.is_some() || only.multi_select.unwrap_or(false) {
        return None;
    }
    Some(Card {
        session: session.to_owned(),
        tool_call_id: question.tool_call_id.clone(),
        kind: "question",
        title: only.question.clone(),
        detail: String::new(),
        diff: String::new(),
        offered: only
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                (
                    index.to_string(),
                    acp::PermissionOptionKind::AllowOnce,
                    option.label.clone(),
                )
            })
            .collect(),
    })
}

/// PNG or JPEG only, checked by content, at most 5 MiB each and 8 MiB per message.
fn decode_images(
    images: Option<Value>,
) -> Result<Vec<crate::prompt_images::PastedImage>, &'static str> {
    let Some(images) = images else {
        return Ok(Vec::new());
    };
    let Value::Array(images) = images else {
        return Err("invalid");
    };
    let mut total = 0usize;
    let mut decoded = Vec::new();
    for image in images {
        let Value::Object(mut image) = image else {
            return Err("invalid");
        };
        let (Some(Value::String(mime)), Some(Value::String(data))) =
            (image.remove("mime"), image.remove("data"))
        else {
            return Err("invalid");
        };
        if !image.is_empty() || data.len() > IMAGE_MAX / 3 * 4 + 4 {
            return Err(if image.is_empty() {
                "too_large"
            } else {
                "invalid"
            });
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| "invalid")?;
        let magic_ok = match mime.as_str() {
            "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            _ => false,
        };
        if !magic_ok {
            return Err("invalid");
        }
        total += bytes.len();
        if bytes.len() > IMAGE_MAX || total > IMAGES_MAX {
            return Err("too_large");
        }
        decoded.push(crate::prompt_images::from_clipboard_data(
            &crate::clipboard::ImageData {
                data: bytes,
                mime_type: mime,
            },
        ));
    }
    Ok(decoded)
}

/// `rows`: this pager's sessions, then F1 roster rows of other processes as view-only (`connected: false`). The hidden
/// home session nobody used is not listed.
pub(crate) fn rows(app: &AppView) -> Value {
    let mut rows = Vec::new();
    let mut local = std::collections::HashSet::new();
    let mut ids: Vec<&AgentId> = app.agents.keys().collect();
    ids.sort_by_key(|id| id.0);
    for id in ids {
        let agent = &app.agents[id];
        let Some(session) = agent.session.session_id.as_ref() else {
            continue;
        };
        if app.home_session_agent == Some(*id)
            && crate::views::dashboard::row::is_empty_top_level(agent)
        {
            continue;
        }
        local.insert(session.0.to_string());
        let activity = super::mirror::activity(agent);
        rows.push(json!({
            "session": session.0.as_ref(),
            "repo": repo(&agent.session.cwd.display().to_string()),
            "title": agent.generated_session_title.clone().unwrap_or_default(),
            "activity": activity,
            "connected": true,
            "owner": true,
        }));
    }
    for entry in &app.leader_roster {
        if local.contains(&entry.session_id) {
            continue;
        }
        rows.push(json!({
            "session": entry.session_id,
            "repo": repo(&entry.cwd),
            "title": entry.title.clone().unwrap_or_default(),
            "activity": format!("{:?}", entry.activity),
            "connected": false,
            "owner": false,
        }));
    }
    json!({ "op": "rows", "rows": rows })
}

fn repo(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
