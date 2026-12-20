//! What a paired phone sees of a session (W-REMOTE 3.4, `W-REMOTE-WIRE.md` "Transport and messages"): `peek` (the
//! last 40 transcript items, each cut at 4 KiB), and `subscribe`, which streams `update`, `pending` and `resolved`
//! through a bounded queue per phone. When the queue overflows, the oldest messages of a session go and the phone gets
//! `resync` for it: it drops what it holds for that session, peeks again and is sent the open card again.
//!
//! Only this pager's own sessions are mirrored, and only the interactions queued here: a request lives in the queue of
//! the process that owns it, so no other process ever offers it to a phone.

use std::collections::{HashMap, VecDeque};

use serde_json::{Value, json};

use super::endpoint::{Card, DeviceId, permission_card, question_card};
use crate::app::agent_view::AgentView;
use crate::scrollback::{RenderBlock, ToolCallBlock};

/// Items in one `transcript`.
pub(crate) const PEEK_ITEMS: usize = 40;
/// Bytes of text per transcript item or update.
pub(crate) const ITEM_CAP: usize = 4 * 1024;
/// Messages waiting for one phone; past this the oldest go and their session is resynced.
pub(crate) const QUEUE: usize = 256;
/// Sessions one phone follows at a time.
pub(crate) const SUBSCRIPTIONS: usize = 16;

/// The session's state as a row and an `activity` update show it.
pub(crate) fn activity(agent: &AgentView) -> &'static str {
    if !agent.permission_queue.is_empty()
        || agent.question_view.is_some()
        || agent.plan_approval_view.is_some()
    {
        "NeedsInput"
    } else if agent.session.state.is_idle() {
        "Idle"
    } else {
        "Working"
    }
}

/// The end of a transcript item that was cut at [`ITEM_CAP`]: the phone shows that the rest is in the terminal.
pub(crate) const CUT: &str = "\n[\u{2026} cut here, the rest is in the terminal]";

/// Text for the phone: escape sequences and control characters other than newline and tab removed.
fn clean(text: &str) -> String {
    strip_ansi_escapes::strip_str(text)
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

/// A transcript item of at most [`ITEM_CAP`] bytes: a longer one is cut at a character boundary and ends with
/// [`CUT`], so nothing is cut without saying so.
fn capped(mut text: String) -> String {
    if text.len() > ITEM_CAP {
        let mut end = ITEM_CAP - CUT.len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(CUT);
    }
    text
}

/// Live text in consecutive pieces of at most [`ITEM_CAP`] bytes, cut at character boundaries; together they are the
/// whole text (an empty text is one empty piece).
fn pieces(mut text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while text.len() > ITEM_CAP {
        let mut end = ITEM_CAP;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, rest) = text.split_at(end);
        out.push(piece);
        text = rest;
    }
    if !text.is_empty() || out.is_empty() {
        out.push(text);
    }
    out
}

/// One scrollback block as a transcript item, whole (a `transcript` caps it, an `update` streams it in pieces):
/// prompts, replies and one line per tool call. Tool output is never sent; an edit is `+N −M <path>`. Thinking and
/// terminal chrome are left out.
fn item(block: &RenderBlock) -> Option<(&'static str, String)> {
    let (role, text) = match block {
        RenderBlock::UserPrompt(prompt) => ("user", prompt.copy_text()),
        RenderBlock::AgentMessage(message) => ("assistant", message.copy_text(true)),
        RenderBlock::ToolCall(ToolCallBlock::Lifecycle(_)) => return None,
        RenderBlock::ToolCall(ToolCallBlock::Edit(edit)) if !edit.summary_untrusted => {
            let (added, removed) = edit.count_changes();
            ("tool", format!("+{added} \u{2212}{removed} {}", edit.path))
        }
        RenderBlock::ToolCall(call) => ("tool", crate::scrollback::export::tool_summary(call)),
        _ => return None,
    };
    Some((role, clean(&text)))
}

fn item_at(agent: &AgentView, index: usize) -> Option<(&'static str, String)> {
    item(&agent.scrollback.entry(index)?.block)
}

/// `transcript` for `peek{session, before?}`: up to [`PEEK_ITEMS`] items older than the opaque cursor `before`.
pub(crate) fn peek(
    agent: &AgentView,
    session: &str,
    before: Option<&str>,
) -> Result<Value, &'static str> {
    let len = agent.scrollback.len();
    let mut index = match before {
        None => len,
        Some(cursor) => cursor.parse::<usize>().map_err(|_| "invalid")?.min(len),
    };
    let mut items = Vec::new();
    while index > 0 && items.len() < PEEK_ITEMS {
        index -= 1;
        if let Some((role, text)) = item_at(agent, index) {
            items.push(json!({ "role": role, "text": capped(text) }));
        }
    }
    items.reverse();
    let mut transcript = json!({ "op": "transcript", "session": session, "items": items });
    if index > 0 {
        transcript["before"] = json!(index.to_string());
    }
    Ok(transcript)
}

/// `transcript` of a row of another process from F1's on-disk tail (at most 40 entries): a tool call is a `tool` item,
/// any other text a `text` item (the tail does not say who wrote it). No older page is offered.
pub(crate) fn remote_transcript(session: &str, tail: Vec<String>) -> Value {
    let items: Vec<Value> = tail
        .iter()
        .rev()
        .take(PEEK_ITEMS)
        .rev()
        .map(|entry| match entry.strip_prefix("Tool \u{b7} ") {
            Some(title) => json!({ "role": "tool", "text": capped(clean(title)) }),
            None => json!({ "role": "text", "text": capped(clean(entry)) }),
        })
        .collect();
    json!({ "op": "transcript", "session": session, "items": items })
}

/// The interaction a phone is shown for `agent`: the front permission request, else a single question it may answer.
/// A question with several parts and a plan review are shown as `terminal` cards with no options: they are answered
/// in the terminal only.
pub(crate) fn open_card(session: &str, agent: &AgentView) -> Option<Card> {
    // A request too long to show whole is answered in the terminal only, and the phone says so (R-441 (3)).
    let shown = |card: Card| {
        if card.terminal_only() {
            terminal_card(
                session,
                &card.tool_call_id,
                "Answer in the terminal: this request is too long to show here",
            )
        } else {
            card
        }
    };
    if let Some(front) = agent.permission_queue.front() {
        return Some(shown(permission_card(session, front)));
    }
    if let Some(question) = agent.question_view.as_ref() {
        return Some(question_card(session, question).map_or_else(
            || terminal_card(session, &question.tool_call_id, "Answer in the terminal"),
            shown,
        ));
    }
    agent.plan_approval_view.as_ref().map(|plan| {
        terminal_card(
            session,
            &plan.tool_call_id,
            "Review the plan in the terminal",
        )
    })
}

fn terminal_card(session: &str, tool_call_id: &str, title: &str) -> Card {
    Card {
        session: session.to_owned(),
        tool_call_id: tool_call_id.to_owned(),
        kind: "terminal",
        title: title.to_owned(),
        detail: String::new(),
        diff: String::new(),
        offered: Vec::new(),
    }
}

/// What one phone was last sent for one session.
struct Seen {
    /// Scrollback entries already streamed.
    entries: usize,
    /// The newest item's whole text as sent, to stream what it grows by.
    tail: Option<String>,
    activity: &'static str,
    /// The open card as sent: (tool_call_id, digest).
    card: Option<(String, [u8; 32])>,
}

#[derive(Default)]
struct Stream {
    sessions: HashMap<String, Seen>,
    queue: VecDeque<(String, Value)>,
    /// Sessions whose messages were dropped, in order; each gets one `resync` before anything else.
    resync: Vec<String>,
}

impl Stream {
    fn push(&mut self, session: &str, message: Value) {
        if self.queue.len() >= QUEUE
            && let Some((dropped, _)) = self.queue.pop_front()
        {
            self.lose(&dropped);
        }
        if self.resync.iter().any(|s| s == session) {
            return;
        }
        self.queue.push_back((session.to_owned(), message));
    }

    /// Drop everything queued for `session` and resync it; its open card is offered again afterwards.
    fn lose(&mut self, session: &str) {
        self.queue.retain(|(s, _)| s != session);
        if !self.resync.iter().any(|s| s == session) {
            self.resync.push(session.to_owned());
        }
        if let Some(seen) = self.sessions.get_mut(session) {
            seen.card = None;
        }
    }
}

/// The subscriptions and queues of every phone connected to this pager.
#[derive(Default)]
pub(crate) struct Mirror {
    streams: HashMap<DeviceId, Stream>,
}

impl Mirror {
    /// Follow `session` from now on; the reply is its open card, if any.
    pub(crate) fn subscribe(
        &mut self,
        device: &DeviceId,
        session: &str,
        agent: &AgentView,
    ) -> Result<Vec<Value>, &'static str> {
        let stream = self.streams.entry(*device).or_default();
        if !stream.sessions.contains_key(session) && stream.sessions.len() >= SUBSCRIPTIONS {
            return Err("too_large");
        }
        let len = agent.scrollback.len();
        let card = open_card(session, agent);
        stream.sessions.insert(
            session.to_owned(),
            Seen {
                entries: len,
                tail: len
                    .checked_sub(1)
                    .and_then(|last| item_at(agent, last))
                    .map(|(_, text)| text),
                activity: activity(agent),
                card: card
                    .as_ref()
                    .map(|card| (card.tool_call_id.clone(), card.digest())),
            },
        );
        stream.resync.retain(|s| s != session);
        stream.queue.retain(|(s, _)| s != session);
        Ok(card.map(|card| card.pending()).into_iter().collect())
    }

    pub(crate) fn unsubscribe(&mut self, device: &DeviceId, session: &str) {
        if let Some(stream) = self.streams.get_mut(device) {
            stream.sessions.remove(session);
            stream.queue.retain(|(s, _)| s != session);
            stream.resync.retain(|s| s != session);
        }
    }

    /// The phone's tunnel ended or its gate closed: nothing more is kept or sent for it.
    pub(crate) fn forget(&mut self, device: &DeviceId) {
        self.streams.remove(device);
    }

    /// Compare each followed session with what this phone was sent and queue the difference. `agent` finds a
    /// session of this pager by its id; a session that is gone resolves its card and ends the subscription.
    pub(crate) fn poll<'a>(
        &mut self,
        device: &DeviceId,
        agent: impl Fn(&str) -> Option<&'a AgentView>,
    ) {
        let Some(stream) = self.streams.get_mut(device) else {
            return;
        };
        let sessions: Vec<String> = stream.sessions.keys().cloned().collect();
        for session in sessions {
            let Some(agent) = agent(&session) else {
                if let Some(Seen {
                    card: Some((tool_call_id, _)),
                    ..
                }) = stream.sessions.remove(&session)
                {
                    stream.push(
                        &session,
                        json!({ "op": "resolved", "session": session, "tool_call_id": tool_call_id }),
                    );
                }
                continue;
            };
            // Until its `resync` is taken, a session queues nothing and its card waits to be offered again.
            let resyncing = stream.resync.contains(&session);
            let mut out = Vec::new();
            let Some(seen) = stream.sessions.get_mut(&session) else {
                continue;
            };
            let resync = transcript_changes(&session, agent, seen, &mut out);
            let now = activity(agent);
            if now != seen.activity {
                seen.activity = now;
                out.push(
                    json!({ "op": "update", "session": session, "kind": "activity", "text": now }),
                );
            }
            let card = open_card(&session, agent);
            let key = card
                .as_ref()
                .map(|card| (card.tool_call_id.clone(), card.digest()));
            if key != seen.card && !resyncing {
                if let Some((tool_call_id, _)) = seen.card.take() {
                    out.push(json!({ "op": "resolved", "session": session, "tool_call_id": tool_call_id }));
                }
                out.extend(card.map(|card| card.pending()));
                seen.card = key;
            }
            if resync {
                stream.lose(&session);
            } else if !resyncing {
                for message in out {
                    stream.push(&session, message);
                }
            }
        }
    }

    /// Up to `room` messages waiting for this phone, `resync` first.
    pub(crate) fn drain(&mut self, device: &DeviceId, room: usize) -> Vec<Value> {
        let Some(stream) = self.streams.get_mut(device) else {
            return Vec::new();
        };
        let resyncs = stream.resync.len().min(room);
        let mut out: Vec<Value> = stream
            .resync
            .drain(..resyncs)
            .map(|session| json!({ "op": "resync", "session": session }))
            .collect();
        let rest = (room - resyncs).min(stream.queue.len());
        out.extend(stream.queue.drain(..rest).map(|(_, message)| message));
        out
    }
}

/// New and grown transcript items since `seen`, as `update`s of at most [`ITEM_CAP`] bytes each (a longer text goes
/// in several, never cut); `true` when the transcript changed in a way an update
/// cannot carry (rewound, cleared, rewritten or too much at once) and the phone has to peek again.
fn transcript_changes(
    session: &str,
    agent: &AgentView,
    seen: &mut Seen,
    out: &mut Vec<Value>,
) -> bool {
    let len = agent.scrollback.len();
    if len < seen.entries || len - seen.entries > PEEK_ITEMS {
        seen.entries = len;
        seen.tail = len
            .checked_sub(1)
            .and_then(|last| item_at(agent, last))
            .map(|(_, text)| text);
        return true;
    }
    let update = |out: &mut Vec<Value>, role: &str, text: &str| {
        let kind = if role == "tool" { "tool" } else { "text" };
        out.extend(pieces(text).into_iter().map(
            |piece| json!({ "op": "update", "session": session, "kind": kind, "text": piece }),
        ));
    };
    if let Some(last) = seen.entries.checked_sub(1) {
        let now = item_at(agent, last);
        match (&seen.tail, &now) {
            (Some(sent), Some((role, text))) if text != sent => {
                let Some(grown) = text.strip_prefix(sent.as_str()) else {
                    return true;
                };
                update(out, role, grown);
            }
            (None, Some(_)) | (Some(_), None) => return true,
            _ => {}
        }
        if len == seen.entries {
            seen.tail = now.map(|(_, text)| text);
            return false;
        }
    }
    for index in seen.entries..len {
        let now = item_at(agent, index);
        if let Some((role, text)) = &now {
            update(out, role, text);
        }
        if index + 1 == len {
            seen.tail = now.map(|(_, text)| text);
        }
    }
    seen.entries = len;
    false
}
