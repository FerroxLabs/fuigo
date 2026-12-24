use snow::{Builder, HandshakeState, StatelessTransportState};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroize as _;

use super::frame::{CHUNK_BYTES, MAX_CIPHERTEXT};
use super::keys::{PeerKey, StaticKey};
use super::offer::Offer;

const PROLOGUE: &[u8] = b"fuigo-remote/1";
/// The machine role's own domain (W-XPEER §§2.2, 3.1): no phone prologue, no fallback between the two.
const PEER_PROLOGUE: &[u8] = b"fuigo-xpeer/1";
const IK: &str = "Noise_IKpsk2_25519_AESGCM_SHA256";
const KK: &str = "Noise_KK_25519_AESGCM_SHA256";
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NoiseError {
    #[error("Invalid Remote handshake or packet")]
    Invalid,
    #[error("Remote transport needs a fresh handshake")]
    Exhausted,
}

impl From<snow::Error> for NoiseError {
    fn from(_: snow::Error) -> Self {
        Self::Invalid
    }
}

pub struct Handshake {
    state: HandshakeState,
    pairing: bool,
}

impl Handshake {
    pub fn pairing(local: &StaticKey, offer: &Offer, initiator: bool) -> Result<Self, NoiseError> {
        Self::build(
            local,
            Some(&offer.host_static),
            Some(offer),
            initiator,
            None,
        )
    }

    pub fn paired(
        local: &StaticKey,
        remote: &[u8; 32],
        initiator: bool,
    ) -> Result<Self, NoiseError> {
        Self::build(local, Some(remote), None, initiator, None)
    }

    /// Machine pairing (W-XPEER §3.1): IK with the offer's secret, the peer domain and the whole binding in the prologue.
    /// The entering machine initiates and knows the offering machine's peer key from the paste.
    pub fn peer_pairing(
        local: &PeerKey,
        remote: Option<&[u8; 32]>,
        psk: &[u8; 32],
        binding: &PeerBinding,
    ) -> Result<Self, NoiseError> {
        // The binding alone says which side starts (REVIEW-1 note 7).
        if binding.pattern != PeerPattern::Ik || (binding.local_initiates && remote.is_none()) {
            return Err(NoiseError::Invalid);
        }
        Self::assemble(
            local.private(),
            remote,
            Some(psk),
            &binding.prologue(),
            binding.local_initiates,
            None,
        )
    }

    /// A paired machine (W-XPEER §2.3): KK with both pinned peer keys; the lower machine ID initiates.
    pub fn peer_paired(
        local: &PeerKey,
        remote: &[u8; 32],
        binding: &PeerBinding,
    ) -> Result<Self, NoiseError> {
        if binding.pattern != PeerPattern::Kk {
            return Err(NoiseError::Invalid);
        }
        Self::assemble(
            local.private(),
            Some(remote),
            None,
            &binding.prologue(),
            binding.local_initiates,
            None,
        )
    }

    fn build(
        local: &StaticKey,
        remote: Option<&[u8; 32]>,
        offer: Option<&Offer>,
        initiator: bool,
        fixed_ephemeral: Option<&[u8; 32]>,
    ) -> Result<Self, NoiseError> {
        let mut prologue = PROLOGUE.to_vec();
        if let Some(offer) = offer {
            prologue.extend(offer.id);
        }
        Self::assemble(
            local.private(),
            remote,
            offer.map(Offer::psk),
            &prologue,
            initiator,
            fixed_ephemeral,
        )
    }

    fn assemble(
        local: &[u8; 32],
        remote: Option<&[u8; 32]>,
        psk: Option<&[u8; 32]>,
        prologue: &[u8],
        initiator: bool,
        #[cfg_attr(not(test), allow(unused_variables))] fixed_ephemeral: Option<&[u8; 32]>,
    ) -> Result<Self, NoiseError> {
        let suite = if psk.is_some() { IK } else { KK };
        let mut builder = Builder::new(suite.parse()?)
            .local_private_key(local)?
            .prologue(prologue)?;
        if let Some(psk) = psk {
            builder = builder.psk(2, psk)?;
        }
        if (psk.is_none() || initiator)
            && let Some(remote) = remote
        {
            builder = builder.remote_public_key(remote)?;
        }
        #[cfg(test)]
        if let Some(key) = fixed_ephemeral {
            builder = builder.fixed_ephemeral_key_for_testing_only(key);
        }
        let state = if initiator {
            builder.build_initiator()?
        } else {
            builder.build_responder()?
        };
        Ok(Self {
            state,
            pairing: psk.is_some(),
        })
    }

    pub fn write(&mut self) -> Result<Vec<u8>, NoiseError> {
        let mut message = vec![0; 96];
        let count = self.state.write_message(&[], &mut message)?;
        message.truncate(count);
        Ok(message)
    }

    pub fn read(&mut self, message: &[u8]) -> Result<(), NoiseError> {
        let expected = if self.pairing && !self.state.is_initiator() {
            96
        } else {
            48
        };
        if message.len() != expected || self.state.read_message(message, &mut [])? != 0 {
            return Err(NoiseError::Invalid);
        }
        Ok(())
    }

    /// The starting side of either two-message pattern (phone IK, machine IK and KK): message 1 now, the transport
    /// when [`Initiated::finish`] reads the answer.
    pub fn initiate(mut self) -> Result<(Initiated, Vec<u8>), NoiseError> {
        let first = self.write()?;
        Ok((Initiated(self), first))
    }

    /// The answering side: read message 1, write message 2, finish. The caller checks the authenticated key.
    pub fn respond(mut self, first: &[u8]) -> Result<Answered, NoiseError> {
        self.read(first)?;
        let second = self.write()?;
        let (transport, remote, code) = self.finish()?;
        Ok((second, transport, remote, code))
    }

    pub fn finish(self) -> Result<(Transport, [u8; 32], Option<PairingCode>), NoiseError> {
        if !self.state.is_handshake_finished() {
            return Err(NoiseError::Invalid);
        }
        let remote = self
            .state
            .get_remote_static()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(NoiseError::Invalid)?;
        let code = self
            .pairing
            .then(|| PairingCode::from_hash(self.state.get_handshake_hash()));
        Ok((
            Transport {
                state: self.state.into_stateless_transport_mode()?,
                send_nonce: 0,
                recv_nonce: 0,
            },
            remote,
            code,
        ))
    }
}

/// Message 2, the transport, the other side's authenticated static key and, for IK, the pairing code.
pub type Answered = (Vec<u8>, Transport, [u8; 32], Option<PairingCode>);

/// A handshake that sent message 1 and waits for message 2.
pub struct Initiated(Handshake);

impl Initiated {
    pub fn finish(
        mut self,
        second: &[u8],
    ) -> Result<(Transport, [u8; 32], Option<PairingCode>), NoiseError> {
        self.0.read(second)?;
        self.0.finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerPattern {
    Ik,
    Kk,
}

/// What both machines bind into a peer prologue (W-XPEER §3.1): `fuigo-xpeer/1`, the pattern byte (1 IK, 2 KK), the
/// verified `sub` in network order, the peer counter K, the offer ID (IK) or pair reference (KK), then
/// `1 M_I E_I 2 M_R E_R`. The two tags fix the roles; a phone prologue never matches one of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerBinding {
    pattern: PeerPattern,
    sub: uuid::Uuid,
    counter: u64,
    reference: [u8; 16],
    initiator: ([u8; 16], [u8; 8]),
    responder: ([u8; 16], [u8; 8]),
    local_initiates: bool,
}

impl PeerBinding {
    /// Pairing: the machine that entered the offer initiates. Equal machine IDs or a zero endpoint are refused.
    pub fn pairing(
        sub: uuid::Uuid,
        counter: u64,
        offer_id: [u8; 16],
        local: ([u8; 16], [u8; 8]),
        remote: ([u8; 16], [u8; 8]),
        local_initiates: bool,
    ) -> Result<Self, NoiseError> {
        let (initiator, responder) = if local_initiates {
            (local, remote)
        } else {
            (remote, local)
        };
        Self::checked(
            PeerPattern::Ik,
            sub,
            counter,
            offer_id,
            initiator,
            responder,
            local_initiates,
        )
    }

    /// A paired machine: the lower machine ID initiates; equal IDs are refused.
    pub fn paired(
        sub: uuid::Uuid,
        counter: u64,
        pair_ref: [u8; 16],
        local: ([u8; 16], [u8; 8]),
        remote: ([u8; 16], [u8; 8]),
    ) -> Result<Self, NoiseError> {
        let local_initiates = local.0 < remote.0;
        let (initiator, responder) = if local_initiates {
            (local, remote)
        } else {
            (remote, local)
        };
        Self::checked(
            PeerPattern::Kk,
            sub,
            counter,
            pair_ref,
            initiator,
            responder,
            local_initiates,
        )
    }

    fn checked(
        pattern: PeerPattern,
        sub: uuid::Uuid,
        counter: u64,
        reference: [u8; 16],
        initiator: ([u8; 16], [u8; 8]),
        responder: ([u8; 16], [u8; 8]),
        local_initiates: bool,
    ) -> Result<Self, NoiseError> {
        if initiator.0 == responder.0
            || initiator.1 == responder.1
            || initiator.1 == [0; 8]
            || responder.1 == [0; 8]
        {
            return Err(NoiseError::Invalid);
        }
        Ok(Self {
            pattern,
            sub,
            counter,
            reference,
            initiator,
            responder,
            local_initiates,
        })
    }

    pub fn local_initiates(&self) -> bool {
        self.local_initiates
    }

    pub fn prologue(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PEER_PROLOGUE.len() + 1 + 16 + 8 + 16 + 2 * 25);
        out.extend(PEER_PROLOGUE);
        out.push(match self.pattern {
            PeerPattern::Ik => 1,
            PeerPattern::Kk => 2,
        });
        out.extend(self.sub.as_bytes());
        out.extend(self.counter.to_be_bytes());
        out.extend(self.reference);
        out.push(1);
        out.extend(self.initiator.0);
        out.extend(self.initiator.1);
        out.push(2);
        out.extend(self.responder.0);
        out.extend(self.responder.1);
        out
    }
}

pub struct Transport {
    state: StatelessTransportState,
    send_nonce: u64,
    recv_nonce: u64,
}

impl Transport {
    pub fn encrypt(&mut self, chunk: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if !(8..=CHUNK_BYTES + 7).contains(&chunk.len()) {
            return Err(NoiseError::Invalid);
        }
        let next = self
            .send_nonce
            .checked_add(1)
            .ok_or(NoiseError::Exhausted)?;
        let mut cipher = vec![0; chunk.len() + 16];
        let size = self
            .state
            .write_message(self.send_nonce, chunk, &mut cipher)?;
        self.send_nonce = next;
        cipher.truncate(size);
        Ok(cipher)
    }

    pub fn decrypt(&mut self, cipher: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if !(24..=MAX_CIPHERTEXT).contains(&cipher.len()) {
            return Err(NoiseError::Invalid);
        }
        let next = self
            .recv_nonce
            .checked_add(1)
            .ok_or(NoiseError::Exhausted)?;
        let mut chunk = vec![0; cipher.len() - 16];
        let size = self
            .state
            .read_message(self.recv_nonce, cipher, &mut chunk)?;
        self.recv_nonce = next;
        chunk.truncate(size);
        Ok(chunk)
    }
}

pub struct PairingCode([u8; 6]);

impl PairingCode {
    fn from_hash(hash: &[u8]) -> Self {
        let number = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) >> 2;
        Self(std::array::from_fn(|i| {
            ALPHABET[((number >> (25 - 5 * i)) & 31) as usize]
        }))
    }

    /// The six characters the phone shows, or the machine that entered a machine offer (W-XPEER §2.2 step 5).
    pub fn shown(&self) -> [u8; 6] {
        self.0
    }

    fn matches(&self, typed: &[u8]) -> bool {
        let valid = typed.len() == 6 && typed.iter().all(|byte| ALPHABET.contains(byte));
        let mut fixed = [0; 6];
        if valid {
            fixed.copy_from_slice(typed);
        }
        (self.0.ct_eq(&fixed).unwrap_u8() & u8::from(valid)) == 1
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    op: String,
    device_name: String,
}

pub struct PendingPair {
    pub offer: Offer,
    sub: uuid::Uuid,
    counter: u64,
    started: bool,
    state: Option<Confirming>,
}

/// The confirmation step both pairings share (`W-REMOTE-WIRE.md` "Offer and Noise", W-XPEER §2.2): the code of the
/// finished IK handshake against what the user types, in constant time; three misses, an expired offer or a changed
/// counter burn it. The save is the caller's: phones `DeviceStore::pair_confirmed`, machines
/// `PeerStore::pair_confirmed`.
pub struct Confirming {
    endpoint: [u8; 8],
    code: PairingCode,
    key: [u8; 32],
    transport: Transport,
    name: Option<String>,
    misses: u8,
}

pub enum Confirmed {
    /// A wrong code with tries left.
    Retry(Confirming),
    /// The end: `Paired` only after the save, `Burned` without one; the IK transport so the other side can be told.
    Done(std::io::Result<Confirmation>, Transport),
}

impl Confirming {
    pub fn new(endpoint: [u8; 8], transport: Transport, key: [u8; 32], code: PairingCode) -> Self {
        Self {
            endpoint,
            code,
            key,
            transport,
            name: None,
            misses: 0,
        }
    }

    pub fn endpoint(&self) -> [u8; 8] {
        self.endpoint
    }

    /// The other side's authenticated static key.
    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The name the other side proved over the IK transport; only once, and only then is a code asked.
    pub fn named(&mut self, name: String) -> bool {
        if self.name.is_some() {
            return false;
        }
        self.name = Some(name);
        true
    }

    pub fn transport(&mut self) -> &mut Transport {
        &mut self.transport
    }

    pub fn into_transport(self) -> Transport {
        self.transport
    }

    /// One typed code. `current` is false once the offer expired or its counter changed: that burns before any
    /// compare. Only a match calls `save`, once, with the proved name and the key.
    pub fn confirm(
        mut self,
        current: bool,
        typed: &[u8],
        save: impl FnOnce(String, [u8; 32]) -> std::io::Result<()>,
    ) -> Confirmed {
        let Some(name) = self.name.take() else {
            return Confirmed::Done(Ok(Confirmation::Burned), self.transport);
        };
        if !current {
            return Confirmed::Done(Ok(Confirmation::Burned), self.transport);
        }
        if !self.code.matches(typed) {
            self.misses += 1;
            if self.misses == 3 {
                return Confirmed::Done(Ok(Confirmation::Burned), self.transport);
            }
            self.name = Some(name);
            return Confirmed::Retry(self);
        }
        let saved = save(name, self.key);
        Confirmed::Done(saved.map(|()| Confirmation::Paired), self.transport)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Confirmation {
    Retry,
    Burned,
    Paired,
}

impl PendingPair {
    pub fn new(offer: Offer, sub: uuid::Uuid, counter: u64) -> Self {
        Self {
            offer,
            sub,
            counter,
            started: false,
            state: None,
        }
    }

    pub fn start(
        &mut self,
        now: u64,
        endpoint: [u8; 8],
        key: &StaticKey,
        ik1: &[u8],
    ) -> Result<Vec<u8>, NoiseError> {
        if std::mem::replace(&mut self.started, true)
            || now >= self.offer.expires
            || endpoint == [0; 8]
        {
            self.state = None;
            return Err(NoiseError::Invalid);
        }
        let (ik2, transport, key, code) =
            Handshake::pairing(key, &self.offer, false)?.respond(ik1)?;
        self.state = Some(Confirming::new(
            endpoint,
            transport,
            key,
            code.ok_or(NoiseError::Invalid)?,
        ));
        Ok(ik2)
    }

    /// The name the phone proved the offer with, while its code is asked.
    pub fn device_name(&self) -> Option<&str> {
        self.state.as_ref()?.name.as_deref()
    }

    /// Give the offer up: no later handshake starts on it, and the IK transport comes back if the handshake had
    /// finished, so the phone can be told `pair_failed`.
    pub fn abandon(&mut self) -> Option<Transport> {
        self.started = true;
        self.state.take().map(|pairing| pairing.transport)
    }

    pub fn prove(
        &mut self,
        now: u64,
        endpoint: [u8; 8],
        ciphertext: &[u8],
    ) -> Result<&str, NoiseError> {
        let mut pair = self.state.take().ok_or(NoiseError::Invalid)?;
        if now >= self.offer.expires || pair.endpoint != endpoint || pair.name.is_some() {
            return Err(NoiseError::Invalid);
        }
        let plain = pair.transport.decrypt(ciphertext)?;
        if !plain.starts_with(&[0, 0, 0, 0, 0, 0, 1]) {
            return Err(NoiseError::Invalid);
        }
        let proof: Hello = serde_json::from_slice(&plain[7..]).map_err(|_| NoiseError::Invalid)?;
        if proof.op != "hello" || !super::offer::valid_device_name(&proof.device_name) {
            return Err(NoiseError::Invalid);
        }
        pair.name = Some(proof.device_name);
        let pair = self.state.insert(pair);
        pair.name.as_deref().ok_or(NoiseError::Invalid)
    }

    pub fn confirm(
        &mut self,
        now: u64,
        typed: &[u8],
        store: &super::devices::DeviceStore,
        counters: &super::devices::PairingCounters,
        host: &StaticKey,
    ) -> (std::io::Result<Confirmation>, Option<Transport>) {
        // The transport comes back even when the device store fails, so the phone can be told.
        let Some(pairing) = self.state.take() else {
            return (Ok(Confirmation::Burned), None);
        };
        let current = now < self.offer.expires && counters.is_current(self.sub, self.counter);
        let (sub, counter) = (self.sub, self.counter);
        let save = |name, key| {
            use base64::Engine as _;
            let device_id =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(super::keys::key_id(&key));
            store.pair_confirmed(
                super::devices::Device {
                    sub,
                    device_id,
                    name,
                    x25519_pub: key,
                    pairing_counter: counter,
                    paired_unix: now,
                    last_seen_unix: now,
                    push: None,
                    confirmation: String::new(),
                },
                counters,
                host,
            )
        };
        match pairing.confirm(current, typed, save) {
            Confirmed::Retry(pairing) => {
                self.state = Some(pairing);
                (Ok(Confirmation::Retry), None)
            }
            Confirmed::Done(result, transport) => (result, Some(transport)),
        }
    }
}

#[cfg(test)]
#[path = "tests/noise.rs"]
mod tests;
