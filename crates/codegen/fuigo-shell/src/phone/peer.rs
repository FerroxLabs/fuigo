//! One closed exchange between two machines of one owner (W-XPEER §3.2, XP/X1): the F1 inbox protocol carried in
//! exchange records over a machine tunnel. No handshake or cryptography here: the tunnel layer (`tunnel.rs`, kind 28,
//! [`super::tunnel::MACHINE`]) carries each record as one message.
//!
//! Every operation is `Hello → Hello → Op → Reply`. The initiator of the tunnel discovers the other inbox once with a
//! hello pair (seq 0, phases 0 and 1) and pins its host ID; after that each side counts its own requests from 1. One
//! request is outstanding each way. Only `List`, `Send` without a watch and `Notice` reach the host, through
//! [`PeerHost`]; `Roster`, `Stop` and a watch are answered `unavailable` before any host method. Decrypted bytes never
//! reach the local socket, the unrestricted server, ACP or the phone dispatcher.

use std::time::{Duration, Instant};

use fuigo_peer::limits::MAX_FRAME_BYTES;
use fuigo_peer::wire::{BoundedId, Hello, HostId, NoticeKind, Op, ReasonText, Reply, WIRE_VERSION};
use serde::Deserialize;
use serde_json::value::RawValue;

/// The whole exchange record (W-XPEER §3.2), checked before parsing.
pub const MAX_RECORD: usize = 65_600;
/// The F1 JSON inside a record, on serialization and on receipt.
pub const MAX_RAW: usize = MAX_FRAME_BYTES;
/// The local frame restored from a record: the four-byte length and the JSON.
pub const MAX_RESTORED: usize = MAX_RAW + 4;
/// One write of a record (`I/conn.rs` WRITE_DEADLINE).
pub const WRITE_DEADLINE: Duration = Duration::from_secs(5);
/// A whole operation, fragments included (`I/conn.rs` EXCHANGE_DEADLINE).
pub const OP_DEADLINE: Duration = Duration::from_secs(10);
/// Shown to the user and the model once delivery is possible and no valid answer came (W-XPEER §3.2).
pub const MAY_HAVE_BEEN_DELIVERED: &str = "may have been delivered; do not resend without checking";
/// Shown when the other machine speaks another wire version or another inbox answers: no downgrade, no retry.
pub const UPDATE_GUIDANCE: &str = "The other machine runs a different version of Fuigo. Update both machines to the same version.";
/// The fixed reason for every operation outside the allowlist, and for a watch.
const NOT_OFFERED: &str = "not offered between machines";

/// Which end of the tunnel names the requester: 1 the KK initiator, 2 the responder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Initiator = 1,
    Responder = 2,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Self::Initiator => Self::Responder,
            Self::Responder => Self::Initiator,
        }
    }

    fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Initiator),
            2 => Some(Self::Responder),
            _ => None,
        }
    }
}

/// Why a record or a step was refused. Field names only, never peer bytes. The caller ends the tunnel on any of
/// them (lost synchronization: fresh KK).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExchangeError {
    #[error("exchange record too large")]
    TooLarge,
    #[error("malformed exchange record")]
    Malformed,
    #[error("exchange out of order")]
    OutOfOrder,
    #[error("unexpected reply")]
    UnexpectedReply,
}

/// One exchange record: `{"op":"exchange","side":S,"seq":N,"phase":P,"frame":<raw F1 JSON>}`. `Debug` prints the
/// frame's length only: it may hold message text.
#[derive(PartialEq, Eq)]
pub struct Record {
    pub side: Side,
    pub seq: u32,
    pub phase: u8,
    /// The F1 JSON exactly as written, without the four-byte length.
    pub json: Vec<u8>,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("side", &self.side)
            .field("seq", &self.seq)
            .field("phase", &self.phase)
            .field("json_len", &self.json.len())
            .finish()
    }
}

impl Record {
    /// Wrap one local F1 frame (four-byte big-endian length, then JSON). The JSON goes in as a value with its bytes
    /// unchanged; never re-serialized or wrapped to fit.
    pub fn encode(
        side: Side,
        seq: u32,
        phase: u8,
        local_frame: &[u8],
    ) -> Result<Vec<u8>, ExchangeError> {
        let (length, json) = local_frame
            .split_first_chunk::<4>()
            .ok_or(ExchangeError::Malformed)?;
        if u32::from_be_bytes(*length) as usize != json.len() || phase > 3 {
            return Err(ExchangeError::Malformed);
        }
        if json.len() > MAX_RAW {
            return Err(ExchangeError::TooLarge);
        }
        // The value must be one JSON value and nothing after it, or the record would not parse at the other end.
        serde_json::from_slice::<&RawValue>(json).map_err(|_| ExchangeError::Malformed)?;
        let mut record = format!(
            r#"{{"op":"exchange","side":{},"seq":{seq},"phase":{phase},"frame":"#,
            side as u8
        )
        .into_bytes();
        record.extend_from_slice(json);
        record.push(b'}');
        if record.len() > MAX_RECORD {
            return Err(ExchangeError::TooLarge);
        }
        Ok(record)
    }

    /// Strictly decode one record: bounded before parsing, `op` first, no other field, the raw frame bounded on its
    /// own and returned byte for byte.
    pub fn decode(bytes: &[u8]) -> Result<Self, ExchangeError> {
        if bytes.len() > MAX_RECORD {
            return Err(ExchangeError::TooLarge);
        }
        if !bytes.starts_with(br#"{"op":"exchange","#) {
            return Err(ExchangeError::Malformed);
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire<'a> {
            op: &'a str,
            side: u8,
            seq: u32,
            phase: u8,
            #[serde(borrow)]
            frame: &'a RawValue,
        }
        let wire: Wire<'_> = serde_json::from_slice(bytes).map_err(|_| ExchangeError::Malformed)?;
        let side = Side::from_wire(wire.side).ok_or(ExchangeError::Malformed)?;
        if wire.op != "exchange" || wire.phase > 3 {
            return Err(ExchangeError::Malformed);
        }
        let json = wire.frame.get().as_bytes();
        if json.len() > MAX_RAW {
            return Err(ExchangeError::TooLarge);
        }
        Ok(Self {
            side,
            seq: wire.seq,
            phase: wire.phase,
            json: json.to_vec(),
        })
    }

    /// The local frame restored from the exact raw length, bounded to [`MAX_RESTORED`].
    pub fn local_frame(&self) -> Result<Vec<u8>, ExchangeError> {
        let length = u32::try_from(self.json.len()).map_err(|_| ExchangeError::TooLarge)?;
        let mut frame = length.to_be_bytes().to_vec();
        frame.extend_from_slice(&self.json);
        if frame.len() > MAX_RESTORED {
            return Err(ExchangeError::TooLarge);
        }
        Ok(frame)
    }
}

/// The local frame of one F1 message, refusing JSON over [`MAX_RAW`] on serialization.
fn local_frame<T: serde::Serialize>(message: &T) -> Result<Vec<u8>, ExchangeError> {
    let json = serde_json::to_vec(message).map_err(|_| ExchangeError::Malformed)?;
    if json.len() > MAX_RAW {
        return Err(ExchangeError::TooLarge);
    }
    let mut frame = (json.len() as u32).to_be_bytes().to_vec();
    frame.extend(json);
    Ok(frame)
}

/// Decode the frame of a record as `T`, strictly (the F1 types deny unknown fields).
fn parse<T: serde::de::DeserializeOwned>(record: &Record) -> Result<T, ExchangeError> {
    record.local_frame()?;
    serde_json::from_slice(&record.json).map_err(|_| ExchangeError::Malformed)
}

/// The host side of the allowlist: the only methods a machine can reach. Each runs the §4 rules of this machine; the
/// sender's claims decide nothing.
pub trait PeerHost {
    fn list(&mut self, page: u32) -> Reply;
    fn send(
        &mut self,
        to: fuigo_peer::address::Address,
        envelope: fuigo_peer::envelope::Envelope,
    ) -> Reply;
    fn notice(&mut self, message_id: BoundedId, kind: NoticeKind) -> Reply;
}

/// What a request of this machine came to.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// The other machine's validated reply, of the kind the op allows (or `Unavailable`).
    Reply(Reply),
    /// Nothing was handed on for delivery: the specific failure, safe to retry by hand.
    NotSent(Failure),
    /// A `Send` whose op was handed on and got no valid answer: [`MAY_HAVE_BEEN_DELIVERED`]; never resent by itself.
    MayHaveBeenDelivered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The deadline passed before the op went out.
    TimedOut,
    /// Another version or another inbox answered: [`UPDATE_GUIDANCE`].
    Update,
    /// The exchange broke (bad record, wrong phase); the tunnel ends.
    Broken,
}

/// Why this machine refuses to start a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error("the other machine has not answered its hello yet")]
    NotDiscovered,
    #[error("a request to this machine is still open")]
    Busy,
    #[error("only list, send and notice go to another machine")]
    NotOffered,
    #[error("start a new connection to this machine")]
    Exhausted,
}

/// What the caller does after a step: write records (in order), learn the pinned inbox, hand an answer to the user.
/// `Debug` prints a record's length only: it may hold message text.
#[derive(PartialEq)]
pub enum Step {
    Write(Vec<u8>),
    Discovered(HostId),
    Answered(Answer),
    /// The exchange cannot go on (its discovery failed): end this tunnel; a fresh KK starts a new exchange.
    End,
    /// An allowed op of the other side for this machine's host, from [`Exchange::receive_deferred`]: its reply goes
    /// back through [`Exchange::reply`], with its request number, within the operation deadline (X2b: the host is
    /// asynchronous).
    Serve(u32, Box<Op>),
}

impl std::fmt::Debug for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write(record) => f.debug_struct("Write").field("len", &record.len()).finish(),
            Self::Discovered(host) => f.debug_tuple("Discovered").field(host).finish(),
            Self::Answered(answer) => f.debug_tuple("Answered").field(answer).finish(),
            Self::End => f.write_str("End"),
            Self::Serve(seq, _) => write!(f, "Serve({seq}, ..)"),
        }
    }
}

struct Requested {
    seq: u32,
    op: Op,
    /// Phase reached: 0 hello sent, 2 op sent (delivery possible from here on).
    phase: u8,
    deadline: Instant,
}

struct Serving {
    seq: u32,
    deadline: Instant,
}

/// The exchange state of one machine tunnel. Created when the tunnel opens; dropped with it.
pub struct Exchange {
    me: Side,
    own: HostId,
    /// The other inbox, pinned by discovery for this endpoint generation.
    peer: Option<HostId>,
    discovering: bool,
    next_seq: u32,
    requested: Option<Requested>,
    /// The last request number the other side used, and the one it is serving now.
    their_last: u32,
    serving: Option<Serving>,
    /// Requests of ours that ended without an answer: their late records are ignored.
    retired: u32,
    /// Another version was answered with this side's hello, or discovery failed: nothing more is served or sent.
    ended: bool,
    /// A deferred op of the other side waiting for its reply: its number and deadline.
    answering: Option<(u32, Instant)>,
    /// The wire version this side speaks (always `WIRE_VERSION` outside tests).
    version: u32,
    /// The first hello met another wire version (either side): the pairing is incompatible until both update.
    other_version: bool,
}

impl Exchange {
    /// A new tunnel. The initiator sends the discovery hello at once.
    pub fn new(me: Side, own: HostId, now: Instant) -> Result<(Self, Vec<Step>), ExchangeError> {
        Self::speaking(me, own, now, WIRE_VERSION)
    }

    /// The same, speaking `version` (tests stand in for another release with it).
    pub(crate) fn speaking(
        me: Side,
        own: HostId,
        now: Instant,
        version: u32,
    ) -> Result<(Self, Vec<Step>), ExchangeError> {
        let mut exchange = Self {
            me,
            own,
            peer: None,
            discovering: me == Side::Initiator,
            next_seq: 1,
            requested: None,
            their_last: 0,
            serving: None,
            retired: 0,
            answering: None,
            ended: false,
            version,
            other_version: false,
        };
        let mut steps = Vec::new();
        if me == Side::Initiator {
            exchange.requested = Some(Requested {
                seq: 0,
                op: Op::List { page: 0 },
                phase: 0,
                deadline: now + OP_DEADLINE,
            });
            steps.push(Step::Write(exchange.hello(me, 0, 0)?));
        }
        Ok((exchange, steps))
    }

    pub fn peer(&self) -> Option<&HostId> {
        self.peer.as_ref()
    }

    /// R-460 (2): the first hello met another wire version, on either side of the tunnel.
    pub fn other_version(&self) -> bool {
        self.other_version
    }

    fn hello(&self, side: Side, seq: u32, phase: u8) -> Result<Vec<u8>, ExchangeError> {
        Record::encode(
            side,
            seq,
            phase,
            &local_frame(&Hello {
                version: self.version,
                host_id: self.own.clone(),
            })?,
        )
    }

    /// Start one request: List, Send without a watch, or Notice. A watch stays local; it is never sent.
    pub fn request(&mut self, now: Instant, op: Op) -> Result<Vec<Step>, RequestError> {
        if !allowed(&op) {
            return Err(RequestError::NotOffered);
        }
        if self.ended {
            return Err(RequestError::Exhausted);
        }
        if self.peer.is_none() || self.discovering {
            return Err(RequestError::NotDiscovered);
        }
        if self.requested.is_some() {
            return Err(RequestError::Busy);
        }
        let seq = self.next_seq;
        self.next_seq = seq.checked_add(1).ok_or(RequestError::Exhausted)?;
        let hello = self
            .hello(self.me, seq, 0)
            .map_err(|_| RequestError::Exhausted)?;
        self.requested = Some(Requested {
            seq,
            op,
            phase: 0,
            deadline: now + OP_DEADLINE,
        });
        Ok(vec![Step::Write(hello)])
    }

    /// Retire whatever passed its deadline: our request gets its answer, a request we serve is dropped.
    pub fn tick(&mut self, now: Instant) -> Vec<Step> {
        if self
            .serving
            .as_ref()
            .is_some_and(|serving| now >= serving.deadline)
        {
            self.serving = None;
        }
        match self.requested.as_ref() {
            Some(requested) if now >= requested.deadline => {
                let discovery = requested.seq == 0;
                let answer = self.retire();
                let mut steps = vec![Step::Answered(answer)];
                if discovery {
                    self.ended = true;
                    steps.push(Step::End);
                }
                steps
            }
            _ => Vec::new(),
        }
    }

    /// The answer of a request that ends without a valid reply; its later records are ignored.
    fn retire(&mut self) -> Answer {
        let Some(requested) = self.requested.take() else {
            return Answer::NotSent(Failure::Broken);
        };
        self.discovering = false;
        self.retired = self.retired.max(requested.seq);
        if requested.phase >= 2 && matches!(requested.op, Op::Send { .. }) {
            Answer::MayHaveBeenDelivered
        } else {
            Answer::NotSent(Failure::TimedOut)
        }
    }

    /// One decrypted record from the tunnel. `Err` ends the tunnel; an open request of ours is answered first in
    /// the returned steps of [`Exchange::broken`].
    pub fn receive(
        &mut self,
        now: Instant,
        bytes: &[u8],
        host: &mut dyn PeerHost,
    ) -> Result<Vec<Step>, ExchangeError> {
        let record = Record::decode(bytes)?;
        if self.ended {
            return Err(ExchangeError::OutOfOrder);
        }
        if record.side == self.me {
            self.answer(record)
        } else {
            self.serve(now, record, Some(host))
        }
    }

    /// [`Exchange::receive`] for an asynchronous host: an allowed op comes back as [`Step::Serve`] and is answered
    /// by [`Exchange::reply`]; everything else is as `receive`.
    pub fn receive_deferred(
        &mut self,
        now: Instant,
        bytes: &[u8],
    ) -> Result<Vec<Step>, ExchangeError> {
        let record = Record::decode(bytes)?;
        if self.ended {
            return Err(ExchangeError::OutOfOrder);
        }
        if record.side == self.me {
            self.answer(record)
        } else {
            self.serve(now, record, None)
        }
    }

    /// The host's reply to the deferred op `seq`. A reply after the operation deadline, or to an op no longer
    /// waiting (a later op took its place), writes nothing: the other side has retired that request.
    pub fn reply(
        &mut self,
        now: Instant,
        seq: u32,
        reply: Reply,
    ) -> Result<Vec<Step>, ExchangeError> {
        let Some((seq, deadline)) = self.answering.take_if(|(waiting, _)| *waiting == seq) else {
            return Ok(Vec::new());
        };
        if self.ended || now >= deadline {
            return Ok(Vec::new());
        }
        Ok(vec![Step::Write(Record::encode(
            self.me.other(),
            seq,
            3,
            &local_frame(&reply)?,
        )?)])
    }

    /// The tunnel ended or a record broke the exchange: our open request gets its final answer.
    pub fn broken(&mut self) -> Option<Answer> {
        let requested = self.requested.as_ref()?;
        Some(
            if requested.phase >= 2 && matches!(requested.op, Op::Send { .. }) {
                self.requested = None;
                Answer::MayHaveBeenDelivered
            } else {
                self.requested = None;
                Answer::NotSent(Failure::Broken)
            },
        )
    }

    /// A record of our own request (phase 1 hello or phase 3 reply).
    fn answer(&mut self, record: Record) -> Result<Vec<Step>, ExchangeError> {
        let Some(requested) = self.requested.as_mut() else {
            // A late record of a retired request is ignored; anything else is out of order.
            return if record.seq <= self.retired {
                Ok(Vec::new())
            } else {
                Err(ExchangeError::OutOfOrder)
            };
        };
        if record.seq != requested.seq {
            return if record.seq <= self.retired {
                Ok(Vec::new())
            } else {
                Err(ExchangeError::OutOfOrder)
            };
        }
        match (requested.phase, record.phase) {
            (0, 1) => {
                let hello: Hello = parse(&record)?;
                let pinned = self.peer.as_ref().is_none_or(|peer| *peer == hello.host_id);
                if hello.version != self.version || !pinned {
                    self.other_version |= record.seq == 0 && hello.version != self.version;
                    // No downgrade, no local locator change: fixed update guidance.
                    self.requested = None;
                    self.discovering = false;
                    let mut steps = vec![Step::Answered(Answer::NotSent(Failure::Update))];
                    // Without a pinned inbox nothing can ever be sent on this tunnel.
                    if record.seq == 0 {
                        self.ended = true;
                        steps.push(Step::End);
                    }
                    return Ok(steps);
                }
                if record.seq == 0 {
                    self.requested = None;
                    self.discovering = false;
                    self.peer = Some(hello.host_id.clone());
                    return Ok(vec![Step::Discovered(hello.host_id)]);
                }
                let op = local_frame(&requested.op)?;
                let write = Record::encode(self.me, requested.seq, 2, &op)?;
                requested.phase = 2;
                Ok(vec![Step::Write(write)])
            }
            (2, 3) => {
                let reply: Reply = parse(&record)?;
                reply
                    .validate()
                    .map_err(|_| ExchangeError::UnexpectedReply)?;
                if !reply_fits(&requested.op, &reply) {
                    return Err(ExchangeError::UnexpectedReply);
                }
                self.requested = None;
                Ok(vec![Step::Answered(Answer::Reply(reply))])
            }
            _ => Err(ExchangeError::OutOfOrder),
        }
    }

    /// A record of the other side's request (phase 0 hello or phase 2 op).
    fn serve(
        &mut self,
        now: Instant,
        record: Record,
        host: Option<&mut dyn PeerHost>,
    ) -> Result<Vec<Step>, ExchangeError> {
        let theirs = self.me.other();
        match (record.phase, self.serving.as_ref()) {
            (0, None) => {
                // Discovery is seq 0 from the initiator, once; then each request is the next number.
                let expected = if record.seq == 0 {
                    theirs == Side::Initiator && self.peer.is_none() && self.their_last == 0
                } else {
                    self.peer.is_some() && Some(record.seq) == self.their_last.checked_add(1)
                };
                if !expected {
                    return Err(ExchangeError::OutOfOrder);
                }
                let hello: Hello = parse(&record)?;
                let pinned = self.peer.as_ref().is_none_or(|peer| *peer == hello.host_id);
                if hello.version != self.version {
                    self.other_version |= record.seq == 0;
                    // Answer with this side's hello first, so the other side shows the update guidance; then
                    // refuse every further record and end the tunnel (no downgrade, nothing pinned).
                    self.ended = true;
                    return Ok(vec![
                        Step::Write(self.hello(theirs, record.seq, 1)?),
                        Step::End,
                    ]);
                }
                if !pinned {
                    return Err(ExchangeError::UnexpectedReply);
                }
                self.their_last = record.seq;
                let mut steps = vec![Step::Write(self.hello(theirs, record.seq, 1)?)];
                if record.seq == 0 {
                    self.peer = Some(hello.host_id.clone());
                    steps.push(Step::Discovered(hello.host_id));
                } else {
                    self.serving = Some(Serving {
                        seq: record.seq,
                        deadline: now + OP_DEADLINE,
                    });
                }
                Ok(steps)
            }
            (2, Some(serving)) if serving.seq == record.seq => {
                let op: Op = parse(&record)?;
                op.validate().map_err(|_| ExchangeError::Malformed)?;
                self.serving = None;
                // The allowlist runs before any host method.
                let reply = if !allowed(&op) {
                    unavailable()
                } else if let Some(host) = host {
                    match op {
                        Op::List { page } => host.list(page),
                        Op::Send { to, envelope, .. } => host.send(to, envelope),
                        Op::Notice { message_id, kind } => host.notice(message_id, kind),
                        Op::Roster { .. } | Op::Stop { .. } => unavailable(),
                    }
                } else {
                    self.answering = Some((record.seq, now + OP_DEADLINE));
                    return Ok(vec![Step::Serve(record.seq, Box::new(op))]);
                };
                Ok(vec![Step::Write(Record::encode(
                    theirs,
                    record.seq,
                    3,
                    &local_frame(&reply)?,
                )?)])
            }
            _ => Err(ExchangeError::OutOfOrder),
        }
    }
}

/// The machine allowlist: List, Send without a watch, Notice. Never Roster or Stop; a watch is `unavailable`.
fn allowed(op: &Op) -> bool {
    match op {
        Op::List { .. } | Op::Notice { .. } => true,
        Op::Send { watch, .. } => !watch,
        Op::Roster { .. } | Op::Stop { .. } => false,
    }
}

/// The only normal reply of each op, or `Unavailable`.
fn reply_fits(op: &Op, reply: &Reply) -> bool {
    matches!(
        (op, reply),
        (_, Reply::Unavailable { .. })
            | (Op::List { .. }, Reply::List { .. })
            | (Op::Send { .. }, Reply::Send { .. })
            | (Op::Notice { .. }, Reply::Notice {})
    )
}

fn unavailable() -> Reply {
    Reply::Unavailable {
        reason: ReasonText::new(NOT_OFFERED).unwrap_or_else(|error| {
            tracing::error!(%error, "fixed peer reason did not fit the wire bound");
            ReasonText::default()
        }),
    }
}

#[cfg(test)]
#[path = "tests/peer.rs"]
mod tests;
