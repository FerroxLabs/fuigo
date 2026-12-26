//! Pairing two machines of one owner (W-XPEER §§2.2, 3.1; R-453, lane XP/X2b): the `fuigo-xpeer:` paste and the
//! IK ceremony over kinds 23 to 25. No sockets here: the caller feeds frames in and sends the [`Outgoing`] frames out.
//!
//! A shows an offer ([`MachinePairing::offer`]); B enters it ([`MachinePairing::enter`]) and starts IK. After IK both
//! send an encrypted `hello` with their machine ID and label, checked against the offer and presence (21). B asks
//! its user ([`PairingEvent::AskConsent`]); on [`MachinePairing::consent`] it sends `consent{}` and shows the code.
//! A then asks for that code ([`PairingEvent::TypeCode`]); [`MachinePairing::typed`] compares it in constant time,
//! three misses burn. On a match A saves its row, sends `consent{pair_ref}` and `saved{}`; B saves and answers
//! `saved{}`. Each side reports [`PairingEvent::Paired`] only after its own save and the other's `saved{}`. A save
//! without the other's acknowledgement is [`PairingEvent::Incomplete`]. Every failure clears the temporary material.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use uuid::Uuid;
use zeroize::Zeroize as _;

use super::devices::PeerRow;
use super::keys::{PeerKey, key_id};
use super::link::{MachineSeen, Outgoing};
use super::noise::{
    Confirmation, Confirmed, Confirming, Handshake, Initiated, PeerBinding, Transport,
};
use super::wire::Endpoint;

/// The only prefix of a machine offer; a phone cannot parse it and this decoder reads nothing else.
pub const PASTE_PREFIX: &str = "fuigo-xpeer:";
/// How long an offer can be entered.
pub const OFFER_SECONDS: u64 = 120;
/// How long a side that saved waits for the other's `saved{}` before saying "Pairing incomplete".
pub const SAVED_WAIT_SECONDS: u64 = 10;
pub const IK1: u8 = 23;
pub const IK2: u8 = 24;
pub const IK_DATA: u8 = 25;

pub const EXPIRED: &str = "The machine offer expired. Run /remote to start again.";
pub const ANOTHER_MACHINE: &str = "Another machine used this offer. Run /remote to start again.";
pub const WRONG_CODE: &str = "Three wrong codes. Run /remote to start again.";
pub const LOST: &str = "The connection changed during pairing. Run /remote to start again.";
pub const FAILED: &str = "Pairing failed. Run /remote to start again.";
pub const STOPPED: &str = "The other machine stopped the pairing. Run /remote to start again.";
pub const CANCELLED: &str = "Pairing cancelled.";
pub const INCOMPLETE: &str = "Pairing incomplete. Remove this machine and pair again.";

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum PairError {
    #[error("Invalid or expired machine offer")]
    InvalidOffer,
    #[error("The other machine is not connected to Fuigo Remote")]
    NotPresent,
    #[error("A machine cannot pair with itself")]
    OwnOffer,
    #[error("Pairing failed. Run /remote to start again.")]
    Failed,
}

/// One machine offer (W-XPEER §3.1 paste): `1 offer_id psk expires peer_static M E relay:U label:L`.
pub struct PeerOffer {
    pub id: [u8; 16],
    psk: [u8; 32],
    pub expires: u64,
    pub peer_static: [u8; 32],
    pub machine_id: [u8; 16],
    pub endpoint: Endpoint,
    pub label: String,
}

impl Drop for PeerOffer {
    fn drop(&mut self) {
        self.psk.zeroize();
    }
}

impl PeerOffer {
    /// The text the user copies on A. Never a URL; never recorded.
    pub fn paste(&self, relay: &str) -> Result<String, PairError> {
        if relay.is_empty() || !relay.is_ascii() || !valid(&self.label) || self.endpoint == [0; 8] {
            return Err(PairError::InvalidOffer);
        }
        let relay_len = u16::try_from(relay.len()).map_err(|_| PairError::InvalidOffer)?;
        let mut bytes = vec![1];
        bytes.extend(self.id);
        bytes.extend(self.psk);
        bytes.extend(self.expires.to_be_bytes());
        bytes.extend(self.peer_static);
        bytes.extend(self.machine_id);
        bytes.extend(self.endpoint);
        bytes.extend(relay_len.to_be_bytes());
        bytes.extend(relay.as_bytes());
        bytes.push(self.label.len() as u8);
        bytes.extend(self.label.as_bytes());
        let text = format!("{PASTE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&bytes));
        bytes.zeroize();
        Ok(text)
    }

    /// Strict decoder: exact prefix, canonical unpadded base64url, version 1, the pinned relay, a valid label and an
    /// offer that has not expired.
    pub fn decode(text: &str, relay: &str, now: u64) -> Result<Self, PairError> {
        let bad = PairError::InvalidOffer;
        let encoded = text.trim().strip_prefix(PASTE_PREFIX).ok_or(bad.clone())?;
        let limit = (1 + 16 + 32 + 8 + 32 + 16 + 8 + 2 + relay.len() + 1 + 128).div_ceil(3) * 4;
        if encoded.len() > limit || relay.is_empty() || !relay.is_ascii() {
            return Err(bad);
        }
        let mut decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| bad.clone())?;
        let result = Self::parse(&decoded, encoded, relay, now);
        decoded.zeroize();
        result
    }

    fn parse(decoded: &[u8], encoded: &str, relay: &str, now: u64) -> Result<Self, PairError> {
        let bad = PairError::InvalidOffer;
        if URL_SAFE_NO_PAD.encode(decoded) != encoded {
            return Err(bad);
        }
        let mut bytes = decoded;
        if take::<1>(&mut bytes)? != [1] {
            return Err(bad);
        }
        let id = take(&mut bytes)?;
        let psk = take(&mut bytes)?;
        let expires = u64::from_be_bytes(take(&mut bytes)?);
        let peer_static = take(&mut bytes)?;
        let machine_id = take(&mut bytes)?;
        let endpoint = take(&mut bytes)?;
        let relay_len = usize::from(u16::from_be_bytes(take(&mut bytes)?));
        let (pinned, mut tail) = bytes.split_at_checked(relay_len).ok_or(bad.clone())?;
        let label_len = usize::from(take::<1>(&mut tail)?[0]);
        let label = std::str::from_utf8(tail).map_err(|_| bad.clone())?;
        if expires <= now
            || endpoint == [0; 8]
            || pinned != relay.as_bytes()
            || tail.len() != label_len
            || !valid(label)
        {
            return Err(bad);
        }
        Ok(Self {
            id,
            psk,
            expires,
            peer_static,
            machine_id,
            endpoint,
            label: label.to_owned(),
        })
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], PairError> {
    let (value, rest) = bytes.split_first_chunk().ok_or(PairError::InvalidOffer)?;
    *bytes = rest;
    Ok(*value)
}

fn valid(label: &str) -> bool {
    super::offer::valid_device_name(label)
}

/// A key fingerprint to show next to the other machine's label: the first 8 bytes of its key ID in hex.
pub fn fingerprint(key: &[u8; 32]) -> String {
    key_id(key)[..8]
        .chunks(2)
        .map(|pair| format!("{:02x}{:02x}", pair[0], pair[1]))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What this machine brings to one attempt, captured when it starts (§2.2 step 3): the verified account, the
/// current peer counter, its own machine ID, endpoint and label, and its peer key (the saved one or a new one held
/// in memory until the save).
pub struct Context {
    pub sub: Uuid,
    pub counter: u64,
    pub machine_id: [u8; 16],
    pub endpoint: Endpoint,
    pub label: String,
    pub key: PeerKey,
}

/// What the pager shows or does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingEvent {
    /// B: the other machine proved its hello. Show the §2.2 warning with its label and key fingerprint, then ask.
    AskConsent { label: String, fingerprint: String },
    /// B after consent: show this six-character code; A types it.
    ShowCode(String),
    /// A: the other machine consented. Show the warning and ask for the code shown there.
    TypeCode { label: String, fingerprint: String },
    /// A: a wrong code with tries left.
    WrongCode { left: u8 },
    /// Both rows are saved: this one and, by its `saved{}`, the other.
    Paired { label: String, pair_ref: [u8; 16] },
    /// This row was saved and the other side's acknowledgement never came.
    Incomplete,
    /// The attempt ended without a pairing; the text says why.
    Failed(&'static str),
}

/// The save of one row (§2.2 step 5): the pager passes `PeerStore::pair_confirmed` with this attempt's key, counters
/// and host key; it rechecks the attempt, subject, counter and pins under the store lock. Blocking file work.
pub type Save<'a> = &'a mut dyn FnMut(PeerRow, &PeerKey) -> std::io::Result<()>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// Waiting for the other machine's hello.
    Hello,
    /// B: waiting for the user. A: waiting for B's consent.
    Consent,
    /// A: waiting for the typed code.
    Code,
    /// B: consented, waiting for A's `consent{pair_ref}`.
    PairRef,
    /// Saved here, waiting for `saved{}` until the deadline.
    Saved,
}

enum Secure {
    /// A (answered IK): the shared confirmation step holds the transport and the code.
    Typing(Box<Confirming>),
    /// B (started IK): the transport and the code it shows.
    Showing(Transport, String),
    /// Between steps of A's confirmation (never observable).
    Taken,
}

struct Talk {
    peer: Endpoint,
    machine: [u8; 16],
    peer_key: [u8; 32],
    secure: Secure,
    step: Step,
    label: Option<String>,
    pair_ref: Option<[u8; 16]>,
    send_id: u32,
    recv_id: u32,
    deadline: u64,
    misses: u8,
}

enum Stage {
    /// A: offer shown, waiting for 23.
    Offered,
    /// B: 23 sent, waiting for 24.
    Started(Box<Initiated>),
    Talking(Box<Talk>),
    Ended,
}

/// One machine pairing attempt, on either side. Dropped (or ended) clears its offer secret, keys and transports.
pub struct MachinePairing {
    ctx: Context,
    offer: PeerOffer,
    shows_offer: bool,
    stage: Stage,
}

impl std::fmt::Debug for MachinePairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MachinePairing(..)")
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Hello {
        v: u8,
        machine_id: String,
        label: String,
    },
    Consent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pair_ref: Option<String>,
    },
    Saved {},
    PairFailed {},
}

impl MachinePairing {
    /// A: a new offer for the given relay. The caller shows the paste privately and keeps the attempt.
    pub fn offer(ctx: Context, now: u64, relay: &str) -> Result<(Self, String), PairError> {
        if ctx.endpoint == [0; 8] || !valid(&ctx.label) {
            return Err(PairError::Failed);
        }
        let offer = PeerOffer {
            id: super::keys::random().map_err(|_| PairError::Failed)?,
            psk: super::keys::random().map_err(|_| PairError::Failed)?,
            expires: now.checked_add(OFFER_SECONDS).ok_or(PairError::Failed)?,
            peer_static: ctx.key.public(),
            machine_id: ctx.machine_id,
            endpoint: ctx.endpoint,
            label: ctx.label.clone(),
        };
        let paste = offer.paste(relay)?;
        Ok((
            Self {
                ctx,
                offer,
                shows_offer: true,
                stage: Stage::Offered,
            },
            paste,
        ))
    }

    /// B: enter A's paste. The offer's machine ID and endpoint must be in the current presence (21); B then starts
    /// IK with its peer key (message 1 goes out as 23).
    pub fn enter(
        ctx: Context,
        paste: &str,
        relay: &str,
        presence: &[MachineSeen],
        now: u64,
    ) -> Result<(Self, Vec<Outgoing>), PairError> {
        let offer = PeerOffer::decode(paste, relay, now)?;
        if offer.machine_id == ctx.machine_id
            || offer.peer_static == ctx.key.public()
            || offer.endpoint == ctx.endpoint
        {
            return Err(PairError::OwnOffer);
        }
        if !presence
            .iter()
            .any(|seen| seen.endpoint == offer.endpoint && seen.machine_id == offer.machine_id)
        {
            return Err(PairError::NotPresent);
        }
        let binding = PeerBinding::pairing(
            ctx.sub,
            ctx.counter,
            offer.id,
            (ctx.machine_id, ctx.endpoint),
            (offer.machine_id, offer.endpoint),
            true,
        )
        .map_err(|_| PairError::Failed)?;
        let (started, first) =
            Handshake::peer_pairing(&ctx.key, Some(&offer.peer_static), &offer.psk, &binding)
                .and_then(Handshake::initiate)
                .map_err(|_| PairError::Failed)?;
        let mut payload = offer.id.to_vec();
        payload.extend(first);
        let out = vec![Outgoing {
            kind: IK1,
            to: offer.endpoint,
            payload,
        }];
        Ok((
            Self {
                ctx,
                offer,
                shows_offer: false,
                stage: Stage::Started(Box::new(started)),
            },
            out,
        ))
    }

    /// Whether the attempt is still running (the link keeps the peer role joined for it).
    pub fn live(&self) -> bool {
        !matches!(self.stage, Stage::Ended)
    }

    /// The offer's expiry (A shows a countdown).
    pub fn expires(&self) -> u64 {
        self.offer.expires
    }

    /// One frame of kinds 23 to 25. `presence` is the latest 21; the sender must be listed there with the machine ID
    /// it proves.
    pub fn frame(
        &mut self,
        kind: u8,
        from: Endpoint,
        payload: &[u8],
        presence: &[MachineSeen],
        now: u64,
        save: Save<'_>,
    ) -> (Vec<Outgoing>, Vec<PairingEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let offered = matches!(self.stage, Stage::Offered);
        let started = matches!(self.stage, Stage::Started(_));
        let talking = match &self.stage {
            Stage::Talking(talk) => Some(talk.peer),
            _ => None,
        };
        match kind {
            IK1 if offered && self.shows_offer => {
                if let Err(why) = self.answer(from, payload, presence, now, &mut out) {
                    self.end(why, &mut out, &mut events);
                }
            }
            // A second handshake on a used offer burns it (§2.2 step 3).
            IK1 if talking.is_some() && self.shows_offer => {
                if payload.get(..16) == Some(&self.offer.id[..]) {
                    self.end(ANOTHER_MACHINE, &mut out, &mut events);
                }
            }
            IK2 if started && !self.shows_offer && from == self.offer.endpoint => {
                if let Err(why) = self.finish(payload, now, &mut out) {
                    self.end(why, &mut out, &mut events);
                }
            }
            IK_DATA if talking == Some(from) => {
                if let Err(why) = self.ik_data(payload, now, save, &mut out, &mut events) {
                    self.end(why, &mut out, &mut events);
                }
            }
            // Frames of other endpoints or out of place before IK finished are not this attempt's.
            _ => {}
        }
        (out, events)
    }

    /// B: the user agreed after the warning. Sends `consent{}` and returns the code to show.
    pub fn consent(&mut self) -> (Vec<Outgoing>, Vec<PairingEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let Stage::Talking(talk) = &mut self.stage else {
            return (out, events);
        };
        if self.shows_offer || talk.step != Step::Consent {
            return (out, events);
        }
        let Secure::Showing(_, code) = &talk.secure else {
            return (out, events);
        };
        let code = code.clone();
        match talk.send(&Message::Consent { pair_ref: None }) {
            Ok(frame) => {
                out.push(frame);
                talk.step = Step::PairRef;
                events.push(PairingEvent::ShowCode(code));
            }
            Err(why) => self.end(why, &mut out, &mut events),
        }
        (out, events)
    }

    /// A: the code the user typed. A match saves this row, then sends `consent{pair_ref}` and `saved{}`.
    pub fn typed(
        &mut self,
        code: &[u8],
        now: u64,
        save: Save<'_>,
    ) -> (Vec<Outgoing>, Vec<PairingEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let current = now < self.offer.expires;
        let Stage::Talking(talk) = &mut self.stage else {
            return (out, events);
        };
        if !self.shows_offer || talk.step != Step::Code {
            return (out, events);
        }
        let Secure::Typing(confirming) = std::mem::replace(&mut talk.secure, Secure::Taken) else {
            return (out, events);
        };
        let mut matched = None;
        // Crockford base32 decoding: case-blind, O reads as 0, I and L read as 1 (review N3).
        let typed = code
            .iter()
            .map(|c| match c.to_ascii_uppercase() {
                b'O' => b'0',
                b'I' | b'L' => b'1',
                c => c,
            })
            .collect::<Vec<_>>();
        match (*confirming).confirm(current, &typed, |name, key| {
            matched = Some((name, key));
            Ok(())
        }) {
            Confirmed::Retry(confirming) => {
                talk.secure = Secure::Typing(Box::new(confirming));
                // Confirming burns at the third miss.
                talk.misses += 1;
                events.push(PairingEvent::WrongCode {
                    left: 3u8.saturating_sub(talk.misses),
                });
            }
            Confirmed::Done(Ok(Confirmation::Paired), transport) => {
                talk.secure = Secure::Showing(transport, String::new());
                let Some((label, key)) = matched else {
                    self.end(FAILED, &mut out, &mut events);
                    return (out, events);
                };
                let pair_ref: [u8; 16] = match super::keys::random() {
                    Ok(pair_ref) => pair_ref,
                    Err(_) => {
                        self.end(FAILED, &mut out, &mut events);
                        return (out, events);
                    }
                };
                let row = row(talk.machine, key, pair_ref, &label, self.ctx.counter, now);
                if save(row, &self.ctx.key).is_err() {
                    self.end(FAILED, &mut out, &mut events);
                    return (out, events);
                }
                talk.pair_ref = Some(pair_ref);
                talk.step = Step::Saved;
                talk.deadline = now.saturating_add(SAVED_WAIT_SECONDS);
                let reference = Some(URL_SAFE_NO_PAD.encode(pair_ref));
                for message in [
                    Message::Consent {
                        pair_ref: reference,
                    },
                    Message::Saved {},
                ] {
                    match talk.send(&message) {
                        Ok(frame) => out.push(frame),
                        Err(_) => {
                            self.stage = Stage::Ended;
                            events.push(PairingEvent::Incomplete);
                            return (out, events);
                        }
                    }
                }
            }
            Confirmed::Done(_, transport) => {
                talk.secure = Secure::Showing(transport, String::new());
                let why = if current { WRONG_CODE } else { EXPIRED };
                self.end(why, &mut out, &mut events);
            }
        }
        (out, events)
    }

    /// The deadlines: the offer's 120 s before both confirmations, then the wait for `saved{}`.
    pub fn tick(&mut self, now: u64) -> (Vec<Outgoing>, Vec<PairingEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        let saved_by = match &self.stage {
            Stage::Talking(talk) if talk.step == Step::Saved => Some(talk.deadline),
            _ => None,
        };
        if let Some(deadline) = saved_by {
            if now >= deadline {
                self.stage = Stage::Ended;
                events.push(PairingEvent::Incomplete);
            }
        } else if self.live() && now >= self.offer.expires {
            self.end(EXPIRED, &mut out, &mut events);
        }
        (out, events)
    }

    /// An endpoint went away (22 or a presence row that vanished). Burns only for the counterpart.
    pub fn lost(&mut self, departed: Endpoint) -> Vec<PairingEvent> {
        let ours = match &self.stage {
            Stage::Talking(talk) => talk.peer == departed,
            Stage::Started(_) => departed == self.offer.endpoint,
            _ => false,
        };
        if ours { self.interrupted() } else { Vec::new() }
    }

    /// This side's endpoint changed, its peer role ended or the counter moved: the attempt cannot go on.
    pub fn interrupted(&mut self) -> Vec<PairingEvent> {
        match std::mem::replace(&mut self.stage, Stage::Ended) {
            Stage::Ended => Vec::new(),
            Stage::Talking(talk) if talk.step == Step::Saved => vec![PairingEvent::Incomplete],
            _ => vec![PairingEvent::Failed(LOST)],
        }
    }

    /// The user cancelled: the other side is told when a tunnel exists.
    pub fn cancel(&mut self) -> (Vec<Outgoing>, Vec<PairingEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        if matches!(&self.stage, Stage::Talking(talk) if talk.step == Step::Saved) {
            self.stage = Stage::Ended;
            events.push(PairingEvent::Incomplete);
        } else if self.live() {
            self.end(CANCELLED, &mut out, &mut events);
        }
        (out, events)
    }

    fn end(&mut self, why: &'static str, out: &mut Vec<Outgoing>, events: &mut Vec<PairingEvent>) {
        if let Stage::Talking(mut talk) = std::mem::replace(&mut self.stage, Stage::Ended) {
            if talk.step == Step::Saved {
                events.push(PairingEvent::Incomplete);
                return;
            }
            if let Ok(frame) = talk.send(&Message::PairFailed {}) {
                out.push(frame);
            }
        }
        events.push(PairingEvent::Failed(why));
    }

    /// A answers IK message 1 (23).
    fn answer(
        &mut self,
        from: Endpoint,
        payload: &[u8],
        presence: &[MachineSeen],
        now: u64,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        if now >= self.offer.expires {
            return Err(EXPIRED);
        }
        if payload.len() != 16 + 96 || payload[..16] != self.offer.id {
            return Ok(());
        }
        let Some(seen) = presence.iter().find(|seen| seen.endpoint == from) else {
            return Err(FAILED);
        };
        if seen.machine_id == self.ctx.machine_id {
            return Err(FAILED);
        }
        let binding = PeerBinding::pairing(
            self.ctx.sub,
            self.ctx.counter,
            self.offer.id,
            (self.ctx.machine_id, self.ctx.endpoint),
            (seen.machine_id, from),
            false,
        )
        .map_err(|_| FAILED)?;
        let (second, transport, remote, code) =
            Handshake::peer_pairing(&self.ctx.key, None, &self.offer.psk, &binding)
                .and_then(|handshake| handshake.respond(&payload[16..]))
                .map_err(|_| FAILED)?;
        let code = code.ok_or(FAILED)?;
        if remote == self.ctx.key.public() {
            return Err(FAILED);
        }
        let mut reply = self.offer.id.to_vec();
        reply.extend(second);
        out.push(Outgoing {
            kind: IK2,
            to: from,
            payload: reply,
        });
        self.stage = Stage::Talking(Box::new(Talk {
            peer: from,
            machine: seen.machine_id,
            peer_key: remote,
            secure: Secure::Typing(Box::new(Confirming::new(from, transport, remote, code))),
            step: Step::Hello,
            label: None,
            pair_ref: None,
            send_id: 0,
            recv_id: 0,
            deadline: self.offer.expires,
            misses: 0,
        }));
        Ok(())
    }

    /// B reads IK message 2 (24): the answer must authenticate the offer's key. Then B's hello goes out.
    fn finish(
        &mut self,
        payload: &[u8],
        now: u64,
        out: &mut Vec<Outgoing>,
    ) -> Result<(), &'static str> {
        if now >= self.offer.expires {
            return Err(EXPIRED);
        }
        if payload.len() != 16 + 48 || payload[..16] != self.offer.id {
            return Err(FAILED);
        }
        let Stage::Started(started) = std::mem::replace(&mut self.stage, Stage::Ended) else {
            return Err(FAILED);
        };
        let (transport, remote, code) = (*started).finish(&payload[16..]).map_err(|_| FAILED)?;
        let code = code.ok_or(FAILED)?;
        if remote != self.offer.peer_static {
            return Err(FAILED);
        }
        let mut talk = Talk {
            peer: self.offer.endpoint,
            machine: self.offer.machine_id,
            peer_key: remote,
            secure: Secure::Showing(
                transport,
                String::from_utf8_lossy(&code.shown()).into_owned(),
            ),
            step: Step::Hello,
            label: None,
            pair_ref: None,
            send_id: 0,
            recv_id: 0,
            deadline: self.offer.expires,
            misses: 0,
        };
        out.push(talk.send(&Message::Hello {
            v: 1,
            machine_id: URL_SAFE_NO_PAD.encode(self.ctx.machine_id),
            label: self.ctx.label.clone(),
        })?);
        self.stage = Stage::Talking(Box::new(talk));
        Ok(())
    }

    /// One IK transport message (25).
    fn ik_data(
        &mut self,
        payload: &[u8],
        now: u64,
        save: Save<'_>,
        out: &mut Vec<Outgoing>,
        events: &mut Vec<PairingEvent>,
    ) -> Result<(), &'static str> {
        let Stage::Talking(talk) = &mut self.stage else {
            return Ok(());
        };
        let Some(message) = talk.receive(payload)? else {
            // Undecryptable: dropped, the receive counter unchanged.
            return Ok(());
        };
        if talk.step != Step::Saved && now >= self.offer.expires {
            return Err(EXPIRED);
        }
        match (message, talk.step, self.shows_offer) {
            (Message::PairFailed {}, _, _) => {
                if talk.step == Step::Saved {
                    self.stage = Stage::Ended;
                    events.push(PairingEvent::Incomplete);
                    return Ok(());
                }
                self.stage = Stage::Ended;
                events.push(PairingEvent::Failed(STOPPED));
            }
            (
                Message::Hello {
                    v: 1,
                    machine_id,
                    label,
                },
                Step::Hello,
                shows_offer,
            ) => {
                // The proved machine ID must be the one presence and the offer named; labels prove nothing else.
                if URL_SAFE_NO_PAD.encode(talk.machine) != machine_id || !valid(&label) {
                    return Err(FAILED);
                }
                talk.label = Some(label.clone());
                talk.step = Step::Consent;
                if shows_offer {
                    let Secure::Typing(confirming) = &mut talk.secure else {
                        return Err(FAILED);
                    };
                    if !confirming.named(label) {
                        return Err(FAILED);
                    }
                    let hello = Message::Hello {
                        v: 1,
                        machine_id: URL_SAFE_NO_PAD.encode(self.ctx.machine_id),
                        label: self.ctx.label.clone(),
                    };
                    out.push(talk.send(&hello)?);
                } else {
                    events.push(PairingEvent::AskConsent {
                        label,
                        fingerprint: fingerprint(&talk.peer_key),
                    });
                }
            }
            (Message::Consent { pair_ref: None }, Step::Consent, true) => {
                talk.step = Step::Code;
                events.push(PairingEvent::TypeCode {
                    label: talk.label.clone().unwrap_or_default(),
                    fingerprint: fingerprint(&talk.peer_key),
                });
            }
            (
                Message::Consent {
                    pair_ref: Some(reference),
                },
                Step::PairRef,
                false,
            ) => {
                let pair_ref: [u8; 16] = URL_SAFE_NO_PAD
                    .decode(&reference)
                    .ok()
                    .filter(|bytes| URL_SAFE_NO_PAD.encode(bytes) == reference)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(FAILED)?;
                let label = talk.label.clone().ok_or(FAILED)?;
                let row = row(
                    talk.machine,
                    talk.peer_key,
                    pair_ref,
                    &label,
                    self.ctx.counter,
                    now,
                );
                if save(row, &self.ctx.key).is_err() {
                    return Err(FAILED);
                }
                talk.pair_ref = Some(pair_ref);
                talk.step = Step::Saved;
                talk.deadline = now.saturating_add(SAVED_WAIT_SECONDS);
                match talk.send(&Message::Saved {}) {
                    Ok(frame) => out.push(frame),
                    Err(_) => {
                        self.stage = Stage::Ended;
                        events.push(PairingEvent::Incomplete);
                        return Ok(());
                    }
                }
                // A's saved{} came right after its consent; it is read next.
            }
            (Message::Saved {}, Step::Saved, _) => {
                let label = talk.label.clone().unwrap_or_default();
                let pair_ref = talk.pair_ref.unwrap_or_default();
                self.stage = Stage::Ended;
                events.push(PairingEvent::Paired { label, pair_ref });
            }
            _ => return Err(FAILED),
        }
        Ok(())
    }
}

fn row(
    machine_id: [u8; 16],
    key: [u8; 32],
    pair_ref: [u8; 16],
    label: &str,
    counter: u64,
    now: u64,
) -> PeerRow {
    PeerRow {
        machine_id,
        peer_static_public: key,
        pair_ref,
        label: label.to_owned(),
        peer_pairing_counter: counter,
        paired_unix: now,
        last_seen_unix: now,
        deliver_without_asking: false,
        confirmation: String::new(),
    }
}

impl Talk {
    fn transport(&mut self) -> Option<&mut Transport> {
        match &mut self.secure {
            Secure::Typing(confirming) => Some(confirming.transport()),
            Secure::Showing(transport, _) => Some(transport),
            Secure::Taken => None,
        }
    }

    /// One message as one chunk (`msg_id`, index 0, last) under the IK transport, as 25.
    fn send(&mut self, message: &Message) -> Result<Outgoing, &'static str> {
        let json = serde_json::to_vec(message).map_err(|_| FAILED)?;
        let mut chunk = self.send_id.to_be_bytes().to_vec();
        chunk.extend([0, 0, 1]);
        chunk.extend(json);
        self.send_id = self.send_id.checked_add(1).ok_or(FAILED)?;
        let to = self.peer;
        let cipher = self
            .transport()
            .ok_or(FAILED)?
            .encrypt(&chunk)
            .map_err(|_| FAILED)?;
        Ok(Outgoing {
            kind: IK_DATA,
            to,
            payload: cipher,
        })
    }

    /// One 25: `None` when it does not decrypt (dropped without advancing the counter); anything malformed, out of
    /// order or not strict WIRE JSON with `op` first fails the attempt.
    fn receive(&mut self, payload: &[u8]) -> Result<Option<Message>, &'static str> {
        let Some(transport) = self.transport() else {
            return Err(FAILED);
        };
        let Ok(plain) = transport.decrypt(payload) else {
            return Ok(None);
        };
        let (header, json) = plain.split_at_checked(7).ok_or(FAILED)?;
        if header[..4] != self.recv_id.to_be_bytes() || header[4..] != [0, 0, 1] {
            return Err(FAILED);
        }
        self.recv_id = self.recv_id.checked_add(1).ok_or(FAILED)?;
        if !json.starts_with(br#"{"op":"#) {
            return Err(FAILED);
        }
        serde_json::from_slice(json).map(Some).map_err(|_| FAILED)
    }
}

#[cfg(test)]
#[path = "tests/peer_pairing.rs"]
mod tests;
