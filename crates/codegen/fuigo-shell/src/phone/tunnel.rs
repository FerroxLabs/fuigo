//! The host's end of the phone tunnels (`W-REMOTE-WIRE.md` "Offer and Noise" and "Transport and messages", design
//! 3.2 and 3.3). It turns the peer frames the link hands over (kinds 10, 12, 13 and 15) into pairing steps and complete
//! application messages, and application messages into frames for the link. It holds no socket and reads no file:
//! the pager supplies the keys of paired devices and confirms a typed code against its device store.
//!
//! Every refusal drops the frame and changes nothing else, except where the wire says to burn an offer or end a
//! tunnel. Only the Noise patterns and the chunk framing of [`super::noise`] and [`super::frame`] are used.

use std::collections::HashMap;
use std::time::Instant;

use super::frame::{Fragmenter, FrameError, MAX_MESSAGE, Reassembler};
use super::keys::StaticKey;
use super::link::Outgoing;
use super::noise::{Confirmation, Handshake, Initiated, NoiseError, PendingPair, Transport};
use super::offer::{InvalidOffer, Offer};
use super::wire::Endpoint;

/// A paired device, by the first 16 bytes of SHA-256 of its static key.
pub type DeviceId = [u8; 16];

const IK1: u8 = 10;
const IK2: u8 = 11;
const IK_DATA: u8 = 12;
const KK1: u8 = 13;
const KK2: u8 = 14;
const DATA: u8 = 15;
const PAIR_REQUIRED: u8 = 16;
/// device_id, the session the relay inserted, Noise message 1.
const KK1_PAYLOAD: usize = 16 + 32 + 48;
const IK1_PAYLOAD: usize = 16 + 96;
/// At most 16 phones and 64 hosts per account; a phone has one tunnel to this process at a time.
const MAX_TUNNELS: usize = 16;
/// Other hosts of the account this process may hold machine tunnels with.
pub const MAX_MACHINE_TUNNELS: usize = 64;
const VERSION: &[u8] = br#"{"op":"version","v":1}"#;
const TOO_LARGE: &[u8] = br#"{"op":"err","code":"too_large"}"#;

/// What [`Keys::kk_key`] knows about a device that starts KK.
pub enum KnownDevice {
    /// Paired, confirmed at this machine and still qualifying: its static key.
    Paired([u8; 32]),
    /// Unknown or revoked: the phone is told to pair again.
    Unknown,
    /// Remote off or signed out here: nothing is answered.
    Closed,
}

/// What one kind of tunnel is carried in: its KK and data frame kinds and the largest message it reassembles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kinds {
    pub kk1: u8,
    pub kk2: u8,
    pub data: u8,
    pub cap: usize,
}

/// Phone tunnels (`W-REMOTE-WIRE.md`): kinds 13 to 15, the outer 8 MiB.
pub const PHONE: Kinds = Kinds {
    kk1: KK1,
    kk2: KK2,
    data: DATA,
    cap: MAX_MESSAGE,
};

/// Machine tunnels (W-XPEER §§3.1, 3.2): kinds 26 to 28; one exchange object is at most 65,600 bytes, and that
/// smaller cap is checked before a buffer grows.
pub const MACHINE: Kinds = Kinds {
    kk1: 26,
    kk2: 27,
    data: 28,
    cap: 65_600,
};

/// The pager's view of its device store, asked at every KK1.
pub trait Keys {
    fn kk_key(&mut self, device: &DeviceId) -> KnownDevice;

    /// Asked again for every message of an open tunnel before it is handed on: a device removed, reset, signed out
    /// or switched off since its KK gets nothing more through, and its tunnel ends. Named apart from the pager's
    /// `Gate::allows`, which its store gate also implements (merge of REM/R3 da0a34cf5).
    fn permits(&mut self, _device: &DeviceId) -> bool {
        true
    }
}

/// Why an offer ended without a pairing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Burned {
    Expired,
    /// A second handshake on the offer (design 3.2 step 6).
    AnotherDevice,
    WrongCode,
    /// The phone or this link went away, or the relay gave this process a new endpoint.
    Lost,
    /// A failed proof, a message out of place, a changed pairing counter or a failed save.
    Failed,
    Cancelled,
}

impl Burned {
    pub fn message(self) -> &'static str {
        match self {
            Self::Expired => "The pairing code expired. Run /remote to start again.",
            Self::AnotherDevice => "Another device tried to pair. Run /remote to start again.",
            Self::WrongCode => "Three wrong codes. Run /remote to start again.",
            Self::Lost => "The connection changed during pairing. Run /remote to start again.",
            Self::Failed => "Pairing failed. Run /remote to start again.",
            Self::Cancelled => "Pairing cancelled.",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// A frame for the link.
    Frame {
        kind: u8,
        to: Endpoint,
        payload: Vec<u8>,
    },
    /// A tunnel finished KK and both version messages: verbs may follow.
    Opened {
        device: DeviceId,
        from: Endpoint,
        /// The phone's session hash the relay put in KK1: push registrations made over this tunnel belong to it.
        session: [u8; 32],
    },
    /// A complete application message from an open tunnel.
    Message {
        device: DeviceId,
        from: Endpoint,
        bytes: Vec<u8>,
    },
    /// The tunnel ended; nothing more is sent to it or taken from it.
    Closed {
        device: DeviceId,
        from: Endpoint,
    },
    /// The phone proved it holds the offer: ask for the code it shows.
    AskCode {
        device_name: String,
    },
    /// A wrong code; `left` tries remain.
    WrongCode {
        left: u8,
    },
    Paired {
        device_name: String,
    },
    Burned(Burned),
}

impl Output {
    pub fn into_outgoing(self) -> Result<Outgoing, Self> {
        match self {
            Self::Frame { kind, to, payload } => Ok(Outgoing { kind, to, payload }),
            other => Err(other),
        }
    }
}

struct Tunnel {
    device: DeviceId,
    session: [u8; 32],
    transport: Transport,
    send: Fragmenter,
    receive: Reassembler,
    /// Set by the phone's `version`, answered at once; nothing else is accepted before it.
    open: bool,
}

/// One offer in flight: the phone that started it and whether its proof was read.
struct Pairing {
    pending: PendingPair,
    peer: Option<Endpoint>,
    asked: bool,
    misses: u8,
}

/// The tunnels of one role, one per remote endpoint, in that role's [`Kinds`]. Losing an endpoint drops its
/// handshake, counters and buffers and nothing else.
pub struct Tunnels {
    kinds: Kinds,
    max: usize,
    tunnels: HashMap<Endpoint, Tunnel>,
    /// KK handshakes this side started, with the key that must answer.
    starting: HashMap<Endpoint, (DeviceId, Initiated, [u8; 32])>,
}

/// One decrypted record of [`Tunnels::receive`].
pub enum Received {
    /// Dropped (undecryptable, a non-final chunk) or the tunnel ended.
    Nothing,
    TooLarge,
    Message {
        device: DeviceId,
        bytes: Vec<u8>,
    },
}

impl Tunnels {
    pub fn new(kinds: Kinds, max: usize) -> Self {
        Self {
            kinds,
            max,
            tunnels: HashMap::new(),
            starting: HashMap::new(),
        }
    }

    pub fn is_open(&self, from: &Endpoint) -> bool {
        self.tunnels.get(from).is_some_and(|tunnel| tunnel.open)
    }

    pub fn device(&self, from: &Endpoint) -> Option<DeviceId> {
        self.tunnels.get(from).map(|tunnel| tunnel.device)
    }

    /// The relay's session hash from a phone KK1 (zero until set, and for machine tunnels).
    pub fn session(&self, from: &Endpoint) -> [u8; 32] {
        self.tunnels
            .get(from)
            .map(|tunnel| tunnel.session)
            .unwrap_or_default()
    }

    pub fn set_session(&mut self, from: &Endpoint, session: [u8; 32]) {
        if let Some(tunnel) = self.tunnels.get_mut(from) {
            tunnel.session = session;
        }
    }

    /// Both versions were exchanged: messages may follow.
    pub fn set_open(&mut self, from: &Endpoint) {
        if let Some(tunnel) = self.tunnels.get_mut(from) {
            tunnel.open = true;
        }
    }

    /// Whether a handshake from or to `from` may start: never over an open tunnel or a pending one, and only within
    /// the bound.
    pub fn admits(&self, from: &Endpoint) -> bool {
        !self.is_open(from)
            && !self.starting.contains_key(from)
            && (self.tunnels.contains_key(from)
                || self.tunnels.len() + self.starting.len() < self.max)
    }

    /// Answer a KK message 1 from `from` with the key `remote` must hold (message 2 goes out as `kk2`). One that is
    /// not yet open is replaced by a newer one; an open one never is.
    pub fn respond(
        &mut self,
        from: Endpoint,
        device: DeviceId,
        handshake: Handshake,
        first: &[u8],
        remote: &[u8; 32],
        out: &mut Vec<Output>,
    ) -> bool {
        if !self.admits(&from) {
            return false;
        }
        let Ok((second, transport, authenticated, _)) = handshake.respond(first) else {
            return false;
        };
        if authenticated != *remote {
            return false;
        }
        out.push(Output::Frame {
            kind: self.kinds.kk2,
            to: from,
            payload: second,
        });
        self.insert(from, device, transport);
        true
    }

    /// Start KK to `to` (message 1 goes out as `kk1` after `prefix`). One pending handshake per endpoint.
    pub fn initiate(
        &mut self,
        to: Endpoint,
        device: DeviceId,
        handshake: Handshake,
        prefix: &[u8],
        remote: [u8; 32],
        out: &mut Vec<Output>,
    ) -> bool {
        if !self.admits(&to) {
            return false;
        }
        let Ok((started, first)) = handshake.initiate() else {
            return false;
        };
        let mut payload = prefix.to_vec();
        payload.extend(first);
        out.push(Output::Frame {
            kind: self.kinds.kk1,
            to,
            payload,
        });
        self.starting.insert(to, (device, started, remote));
        true
    }

    /// KK message 2 for a handshake this side started. A failed one is dropped and touches no tunnel.
    pub fn finish(&mut self, from: Endpoint, second: &[u8]) -> bool {
        let Some((device, started, remote)) = self.starting.remove(&from) else {
            return false;
        };
        match started.finish(second) {
            Ok((transport, authenticated, _)) if authenticated == remote => {
                self.insert(from, device, transport);
                true
            }
            _ => false,
        }
    }

    fn insert(&mut self, from: Endpoint, device: DeviceId, transport: Transport) {
        self.tunnels.insert(
            from,
            Tunnel {
                device,
                session: [0; 32],
                transport,
                send: Fragmenter::default(),
                receive: Reassembler::capped(self.kinds.cap),
                open: false,
            },
        );
    }

    /// One data record from `from`. An undecryptable one is dropped without advancing the receive counter.
    pub fn receive(
        &mut self,
        at: Instant,
        from: Endpoint,
        payload: &[u8],
        out: &mut Vec<Output>,
    ) -> Received {
        let Some(tunnel) = self.tunnels.get_mut(&from) else {
            return Received::Nothing;
        };
        let plain = match tunnel.transport.decrypt(payload) {
            Ok(plain) => plain,
            Err(NoiseError::Invalid) => return Received::Nothing,
            Err(NoiseError::Exhausted) => {
                self.close(from, out);
                return Received::Nothing;
            }
        };
        match tunnel.receive.chunk(at, &plain) {
            Ok(Some(bytes)) => Received::Message {
                device: tunnel.device,
                bytes,
            },
            Ok(None) => Received::Nothing,
            Err(FrameError::TooLarge) => Received::TooLarge,
            Err(FrameError::Rehandshake) => {
                self.close(from, out);
                Received::Nothing
            }
        }
    }

    /// Frames for one message to `to`. Over the cap, or a tunnel whose counters would wrap, ends here.
    pub fn seal(&mut self, to: Endpoint, message: &[u8], out: &mut Vec<Output>) {
        let kind = self.kinds.data;
        let cap = self.kinds.cap;
        let Some(tunnel) = self.tunnels.get_mut(&to) else {
            return;
        };
        let chunks = match tunnel.send.message(message) {
            Ok(chunks) if message.len() <= cap => chunks,
            // Too large for one message, or the message ids would wrap: a fresh KK starts over.
            _ => return self.close(to, out),
        };
        let mut frames = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            match tunnel.transport.encrypt(&chunk) {
                Ok(cipher) => frames.push(Output::Frame {
                    kind,
                    to,
                    payload: cipher,
                }),
                Err(_) => return self.close(to, out),
            }
        }
        out.extend(frames);
    }

    /// Partial messages past their deadline, per endpoint.
    pub fn expire(&mut self, at: Instant) -> Vec<(Endpoint, usize)> {
        self.tunnels
            .iter_mut()
            .map(|(from, tunnel)| (*from, tunnel.receive.expire(at)))
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    /// End everything of `from`: its tunnel, a handshake to it, ciphertext state and buffers.
    pub fn close(&mut self, from: Endpoint, out: &mut Vec<Output>) {
        self.starting.remove(&from);
        if let Some(tunnel) = self.tunnels.remove(&from)
            && tunnel.open
        {
            out.push(Output::Closed {
                device: tunnel.device,
                from,
            });
        }
    }

    pub fn close_all(&mut self, out: &mut Vec<Output>) {
        self.starting.clear();
        let all: Vec<Endpoint> = self.tunnels.keys().copied().collect();
        for from in all {
            self.close(from, out);
        }
    }
}

pub struct Host {
    key: StaticKey,
    me: Option<Endpoint>,
    tunnels: Tunnels,
    pairing: Option<Pairing>,
}

impl Host {
    pub fn new(key: StaticKey) -> Self {
        Self {
            key,
            me: None,
            tunnels: Tunnels::new(PHONE, MAX_TUNNELS),
            pairing: None,
        }
    }

    /// The link is ready at `endpoint`. A new endpoint ends the old offer: it named the old one.
    pub fn ready(&mut self, endpoint: Endpoint) -> Vec<Output> {
        let mut out = Vec::new();
        if self.me.is_some_and(|me| me != endpoint) {
            self.close_all(&mut out);
            self.burn(Burned::Lost, &mut out);
        }
        self.me = Some(endpoint);
        out
    }

    /// The socket closed: every tunnel and the offer go with it.
    pub fn down(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        self.me = None;
        self.close_all(&mut out);
        self.burn(Burned::Lost, &mut out);
        out
    }

    /// The relay reported `departed` gone: its tunnel, partial messages and any offer it started end.
    pub fn lost(&mut self, departed: Endpoint) -> Vec<Output> {
        let mut out = Vec::new();
        self.close(departed, &mut out);
        if self
            .pairing
            .as_ref()
            .is_some_and(|pairing| pairing.peer == Some(departed))
        {
            self.burn(Burned::Lost, &mut out);
        }
        out
    }

    /// End the tunnel from `from`, for a device that is no longer allowed.
    pub fn end(&mut self, from: Endpoint) -> Vec<Output> {
        let mut out = Vec::new();
        self.close(from, &mut out);
        out
    }

    pub fn is_open(&self, from: &Endpoint) -> bool {
        self.tunnels.is_open(from)
    }

    /// A one-time offer for this ready endpoint at pairing counter `counter`; any earlier offer is burnt.
    pub fn offer(
        &mut self,
        now: u64,
        sub: uuid::Uuid,
        counter: u64,
        label: String,
    ) -> Result<&Offer, InvalidOffer> {
        let me = self.me.ok_or(InvalidOffer)?;
        self.pairing = None;
        let offer = Offer::new(now, self.key.public(), me, label)?;
        let pairing = self.pairing.insert(Pairing {
            pending: PendingPair::new(offer, sub, counter),
            peer: None,
            asked: false,
            misses: 0,
        });
        Ok(&pairing.pending.offer)
    }

    pub fn offer_pending(&self) -> bool {
        self.pairing.is_some()
    }

    pub fn cancel_offer(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        self.burn(Burned::Cancelled, &mut out);
        out
    }

    /// The offer's clock and every reassembly deadline: an expired offer burns, an expired partial message is
    /// dropped with one `too_large`.
    pub fn tick(&mut self, now: u64, at: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        if self
            .pairing
            .as_ref()
            .is_some_and(|pairing| now >= pairing.pending.offer.expires)
        {
            self.burn(Burned::Expired, &mut out);
        }
        for (from, count) in self.tunnels.expire(at) {
            for _ in 0..count {
                out.extend(self.send(from, TOO_LARGE));
            }
        }
        out
    }

    /// One peer frame from the link.
    pub fn peer(
        &mut self,
        now: u64,
        at: Instant,
        kind: u8,
        from: Endpoint,
        payload: &[u8],
        keys: &mut dyn Keys,
    ) -> Vec<Output> {
        let mut out = Vec::new();
        if self.me.is_none() || from == [0; 8] {
            return out;
        }
        match kind {
            IK1 => self.ik1(now, from, payload, &mut out),
            IK_DATA => self.ik_data(now, from, payload, &mut out),
            KK1 => self.kk1(from, payload, keys, &mut out),
            DATA => self.transport_data(at, from, payload, keys, &mut out),
            _ => {}
        }
        out
    }

    /// The code typed at the terminal for the phone that proved the offer. Only a match writes the pairing, under the
    /// device lock with the counter rechecked there; the phone hears `paired` only after that save.
    pub fn confirm(
        &mut self,
        now: u64,
        typed: &[u8],
        store: &super::devices::DeviceStore,
        counters: &super::devices::PairingCounters,
    ) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(mut pairing) = self.pairing.take() else {
            return out;
        };
        let Some(peer) = pairing.peer.filter(|_| pairing.asked) else {
            self.pairing = Some(pairing);
            return out;
        };
        let device_name = pairing.pending.device_name().map(str::to_owned);
        let (result, transport) = pairing
            .pending
            .confirm(now, typed, store, counters, &self.key);
        let reply: &[u8] = match result {
            Ok(Confirmation::Retry) => {
                pairing.misses += 1;
                out.push(Output::WrongCode {
                    left: 3 - pairing.misses,
                });
                self.pairing = Some(pairing);
                return out;
            }
            Ok(Confirmation::Paired) => {
                out.push(Output::Paired {
                    device_name: device_name.unwrap_or_default(),
                });
                br#"{"op":"paired"}"#
            }
            Ok(Confirmation::Burned) => {
                out.push(Output::Burned(if now >= pairing.pending.offer.expires {
                    Burned::Expired
                } else if pairing.misses == 2 {
                    Burned::WrongCode
                } else {
                    Burned::Failed
                }));
                br#"{"op":"pair_failed"}"#
            }
            Err(_) => {
                out.push(Output::Burned(Burned::Failed));
                br#"{"op":"pair_failed"}"#
            }
        };
        if let Some(transport) = transport {
            send_ik(transport, peer, reply, &mut out);
        }
        out
    }

    /// Frames for one application message to the open tunnel `to`. A tunnel whose counters would wrap ends here; the
    /// phone runs a fresh KK.
    pub fn send(&mut self, to: Endpoint, message: &[u8]) -> Vec<Output> {
        let mut out = Vec::new();
        if self.is_open(&to) {
            self.seal(to, message, &mut out);
        }
        out
    }

    fn ik1(&mut self, now: u64, from: Endpoint, payload: &[u8], out: &mut Vec<Output>) {
        let Some(pairing) = self.pairing.as_mut() else {
            return;
        };
        if payload.len() != IK1_PAYLOAD || payload[..16] != pairing.pending.offer.id {
            return;
        }
        // A second handshake on this offer burns it; the first phone is told when its transport is usable.
        if pairing.peer.is_some() {
            if let (Some(peer), Some(transport)) = (pairing.peer, pairing.pending.abandon()) {
                send_ik(transport, peer, br#"{"op":"pair_failed"}"#, out);
            }
            self.burn(Burned::AnotherDevice, out);
            return;
        }
        pairing.peer = Some(from);
        let expired = now >= pairing.pending.offer.expires;
        match pairing.pending.start(now, from, &self.key, &payload[16..]) {
            Ok(ik2) => {
                let mut reply = pairing.pending.offer.id.to_vec();
                reply.extend(ik2);
                out.push(Output::Frame {
                    kind: IK2,
                    to: from,
                    payload: reply,
                });
            }
            Err(_) => self.burn(
                if expired {
                    Burned::Expired
                } else {
                    Burned::Failed
                },
                out,
            ),
        }
    }

    fn ik_data(&mut self, now: u64, from: Endpoint, payload: &[u8], out: &mut Vec<Output>) {
        let Some(pairing) = self.pairing.as_mut() else {
            return;
        };
        if pairing.peer != Some(from) {
            return;
        }
        // Only `hello` travels over IK, once; anything after it is out of place and burns the offer.
        if pairing.asked {
            if let Some(transport) = pairing.pending.abandon() {
                send_ik(transport, from, br#"{"op":"pair_failed"}"#, out);
            }
            self.burn(Burned::Failed, out);
            return;
        }
        match pairing.pending.prove(now, from, payload) {
            Ok(name) => {
                let device_name = name.to_owned();
                pairing.asked = true;
                out.push(Output::AskCode { device_name });
            }
            Err(_) => self.burn(Burned::Failed, out),
        }
    }

    fn kk1(&mut self, from: Endpoint, payload: &[u8], keys: &mut dyn Keys, out: &mut Vec<Output>) {
        if payload.len() != KK1_PAYLOAD {
            return;
        }
        // A working tunnel is never replaced by a handshake on the same endpoint (a replay, or a stray retry).
        if !self.tunnels.admits(&from) {
            return;
        }
        let device: DeviceId = payload[..16].try_into().unwrap_or_default();
        let remote = match keys.kk_key(&device) {
            KnownDevice::Paired(remote) => remote,
            KnownDevice::Unknown => {
                out.push(Output::Frame {
                    kind: PAIR_REQUIRED,
                    to: from,
                    payload: Vec::new(),
                });
                return;
            }
            KnownDevice::Closed => return,
        };
        // One exchange per endpoint pair at a time: a newer KK1 on a tunnel not yet open replaces it.
        if let Ok(handshake) = Handshake::paired(&self.key, &remote, false)
            && self
                .tunnels
                .respond(from, device, handshake, &payload[48..], &remote, out)
        {
            self.tunnels
                .set_session(&from, payload[16..48].try_into().unwrap_or_default());
        }
    }

    fn transport_data(
        &mut self,
        at: Instant,
        from: Endpoint,
        payload: &[u8],
        keys: &mut dyn Keys,
        out: &mut Vec<Output>,
    ) {
        let open = self.tunnels.is_open(&from);
        let (device, message) = match self.tunnels.receive(at, from, payload, out) {
            Received::Nothing => return,
            Received::TooLarge => {
                // Before `version` no verb and no answer; after it the phone is told.
                if open {
                    self.tunnels.seal(from, TOO_LARGE, out);
                } else {
                    self.tunnels.close(from, out);
                }
                return;
            }
            Received::Message { device, bytes } => (device, bytes),
        };
        if open {
            if !keys.permits(&device) {
                return self.tunnels.close(from, out);
            }
            out.push(Output::Message {
                device,
                from,
                bytes: message,
            });
            return;
        }
        // The first message each way is `version`, phone first; anything else ends the tunnel. A phone of another
        // wire version first hears this host's, so it can show the update guidance (REM/R3 review note 4).
        if message != VERSION {
            let other_version = serde_json::from_slice::<serde_json::Value>(&message)
                .is_ok_and(|value| value.get("op").and_then(|op| op.as_str()) == Some("version"));
            if other_version {
                self.seal(from, VERSION, out);
            }
            return self.close(from, out);
        }
        self.tunnels.set_open(&from);
        self.seal(from, VERSION, out);
        if self.tunnels.is_open(&from) {
            out.push(Output::Opened {
                device,
                from,
                session: self.tunnels.session(&from),
            });
        }
    }

    fn seal(&mut self, to: Endpoint, message: &[u8], out: &mut Vec<Output>) {
        self.tunnels.seal(to, message, out);
    }

    fn close(&mut self, from: Endpoint, out: &mut Vec<Output>) {
        self.tunnels.close(from, out);
    }

    fn close_all(&mut self, out: &mut Vec<Output>) {
        self.tunnels.close_all(out);
    }

    fn burn(&mut self, why: Burned, out: &mut Vec<Output>) {
        if self.pairing.take().is_some() {
            out.push(Output::Burned(why));
        }
    }
}

/// One message over the IK transport (`paired` or `pair_failed`), id 0, then the IK keys are dropped.
fn send_ik(mut transport: Transport, to: Endpoint, message: &[u8], out: &mut Vec<Output>) {
    let Ok(chunks) = Fragmenter::default().message(message) else {
        return;
    };
    for chunk in chunks {
        if let Ok(cipher) = transport.encrypt(&chunk) {
            out.push(Output::Frame {
                kind: IK_DATA,
                to,
                payload: cipher,
            });
        }
    }
}

#[cfg(test)]
#[path = "tests/tunnel.rs"]
mod tests;
