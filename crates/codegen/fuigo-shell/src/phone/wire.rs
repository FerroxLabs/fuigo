//! Binary envelopes shared by the host link and its relay fixture.

use super::{frame::MAX_CIPHERTEXT, offer::valid_label};

pub type Endpoint = [u8; 8];
const RELAY: Endpoint = [0; 8];
const HEADER: usize = 17;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Host,
    Phone,
}

#[derive(Clone, Copy)]
pub enum Route {
    Client(Role),
    Forwarded(Role),
    Control(Role),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Malformed Fuigo Remote frame")]
pub struct InvalidFrame;

pub struct Frame<'a> {
    pub kind: u8,
    pub from: Endpoint,
    pub to: Endpoint,
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    pub fn decode(bytes: &'a [u8], route: Route) -> Result<Self, InvalidFrame> {
        let (header, payload) = bytes.split_first_chunk::<HEADER>().ok_or(InvalidFrame)?;
        let frame = Self {
            kind: header[0],
            from: header[1..9].try_into().map_err(|_| InvalidFrame)?,
            to: header[9..17].try_into().map_err(|_| InvalidFrame)?,
            payload,
        };
        frame.validate(route)?;
        Ok(frame)
    }

    pub fn encode(&self, route: Route) -> Result<Vec<u8>, InvalidFrame> {
        self.validate(route)?;
        let mut bytes = Vec::with_capacity(HEADER + self.payload.len());
        bytes.push(self.kind);
        bytes.extend(self.from);
        bytes.extend(self.to);
        bytes.extend(self.payload);
        Ok(bytes)
    }

    fn validate(&self, route: Route) -> Result<(), InvalidFrame> {
        use Role::{Host, Phone};
        let payload = self.payload;
        let size = payload.len();
        let kind = self.kind;
        let peer = |role| match kind {
            10 | 13 => role == Phone,
            11 | 14 | 16 => role == Host,
            12 | 15 => true,
            // Machines (W-XPEER §3.1): host to host only; phones never send or receive these.
            23..=28 => role == Host,
            _ => false,
        };
        let direction_ok = match route {
            Route::Client(role) => {
                self.from == RELAY
                    && if self.to == RELAY {
                        matches!((role, kind), (Host, 2 | 3 | 17 | 19) | (Phone, 5))
                    } else {
                        peer(role)
                    }
            }
            Route::Forwarded(sender) => {
                self.from != RELAY && self.to != RELAY && self.from != self.to && peer(sender)
            }
            Route::Control(recipient) => {
                self.from == RELAY
                    && self.to != RELAY
                    && matches!(
                        (recipient, kind),
                        (Host, 1 | 4 | 8 | 18 | 20 | 21 | 22) | (Phone, 6) | (_, 7 | 9)
                    )
            }
        };
        if !direction_ok {
            return Err(InvalidFrame);
        }
        let valid = match kind {
            1 => host_state(payload),
            2 => payload.get(16..).is_some_and(single_label),
            3 | 4 => size == 8,
            5 => single_label(payload),
            6 => presence(payload),
            7 => size == 24,
            8 => size == 32,
            9 => size == 8 && payload != RELAY && payload != self.to,
            10 => size == 16 + 96,
            11 => size == 16 + 48,
            12 | 15 => (24..=MAX_CIPHERTEXT).contains(&size),
            13 => {
                if matches!(route, Route::Forwarded(_)) {
                    size == 16 + 32 + 48
                } else {
                    size == 16 + 48
                }
            }
            14 => size == 48,
            16 => payload.is_empty(),
            17 => payload[..] == [1, 0] || payload[..] == [1, 1],
            18..=20 => size == 8,
            21 => presence(payload),
            22 => size == 8 && payload != RELAY && payload != self.to,
            23 => size == 16 + 96,
            24 | 26 => size == 16 + 48,
            25 | 28 => (24..=MAX_CIPHERTEXT).contains(&size),
            27 => size == 48,
            _ => false,
        };
        if valid { Ok(()) } else { Err(InvalidFrame) }
    }
}

fn host_state(payload: &[u8]) -> bool {
    let Some((header, items)) = payload.split_first_chunk::<10>() else {
        return false;
    };
    let count = usize::from(u16::from_be_bytes([header[8], header[9]]));
    let (keys, tail) = items.as_chunks::<32>();
    count <= 256
        && keys.len() == count
        && tail.is_empty()
        && keys.windows(2).all(|pair| pair[0] < pair[1])
}

fn presence(payload: &[u8]) -> bool {
    let Some((&count, mut items)) = payload.split_first() else {
        return false;
    };
    if count > 64 {
        return false;
    }
    let mut previous = RELAY;
    for _ in 0..count {
        let Some((fixed, tail)) = items.split_first_chunk::<24>() else {
            return false;
        };
        let Ok(endpoint) = Endpoint::try_from(&fixed[..8]) else {
            return false;
        };
        if endpoint <= previous {
            return false;
        }
        previous = endpoint;
        let Some(rest) = after_label(tail) else {
            return false;
        };
        items = rest;
    }
    items.is_empty()
}

fn single_label(bytes: &[u8]) -> bool {
    after_label(bytes).is_some_and(<[u8]>::is_empty)
}

fn after_label(bytes: &[u8]) -> Option<&[u8]> {
    let (&size, tail) = bytes.split_first()?;
    let (text, rest) = tail.split_at_checked(usize::from(size))?;
    valid_label(std::str::from_utf8(text).ok()?).then_some(rest)
}

/// The `answer` digest (W-REMOTE-WIRE "Transport and messages"): session, tool call id, title, full detail, full diff,
/// then every offered option id in original order, each prefixed by its u32 big-endian byte length, hashed with
/// SHA-256 before any display truncation.
pub fn answer_digest<'a>(
    session: &str,
    tool_call_id: &str,
    title: &str,
    detail: &str,
    diff: &str,
    option_ids: impl IntoIterator<Item = &'a str>,
) -> [u8; 32] {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    let mut field = |text: &str| {
        hash.update((text.len() as u32).to_be_bytes());
        hash.update(text.as_bytes());
    };
    for text in [session, tool_call_id, title, detail, diff] {
        field(text);
    }
    for id in option_ids {
        field(id);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_kinds_directions_and_lengths() {
        use Role::{Host, Phone};
        let host = [1; 8];
        let phone = [2; 8];
        let mut state = vec![0; 10];
        state[7] = 7;
        state[9] = 1;
        state.extend([16; 32]);
        let mut host_label = vec![0; 16];
        host_label.extend(b"\x04Desk");
        let mut presence = vec![1];
        presence.extend(host);
        presence.extend([0; 16]);
        presence.extend(b"\x04Desk");
        let rows: &[(u8, Endpoint, Endpoint, &[u8], Route)] = &[
            (1, RELAY, host, &state, Route::Control(Host)),
            (2, RELAY, RELAY, &host_label, Route::Client(Host)),
            (3, RELAY, RELAY, &[0; 8], Route::Client(Host)),
            (4, RELAY, host, &[0; 8], Route::Control(Host)),
            (5, RELAY, RELAY, b"\x05Phone", Route::Client(Phone)),
            (6, RELAY, phone, &presence, Route::Control(Phone)),
            (7, RELAY, host, &[0; 24], Route::Control(Host)),
            (8, RELAY, host, &[0; 32], Route::Control(Host)),
            (9, RELAY, host, &phone, Route::Control(Host)),
            (10, RELAY, host, &[0; 112], Route::Client(Phone)),
            (11, RELAY, phone, &[0; 64], Route::Client(Host)),
            (12, host, phone, &[0; 24], Route::Forwarded(Host)),
            (13, RELAY, host, &[0; 64], Route::Client(Phone)),
            (13, phone, host, &[0; 96], Route::Forwarded(Phone)),
            (14, RELAY, phone, &[0; 48], Route::Client(Host)),
            (15, host, phone, &[0; 24], Route::Forwarded(Host)),
            (16, RELAY, phone, &[], Route::Client(Host)),
        ];
        for &(kind, from, to, payload, route) in rows {
            let frame = Frame {
                kind,
                from,
                to,
                payload,
            };
            let encoded = frame.encode(route).unwrap();
            assert!(Frame::decode(&encoded, route).is_ok(), "kind {kind}");
            if kind != 12 && kind != 15 {
                let mut trailing = encoded.clone();
                trailing.push(0);
                assert!(Frame::decode(&trailing, route).is_err(), "kind {kind}");
            }
            if kind == 1 {
                assert_eq!(encoded.len(), 59);
            }
            if kind == 7 {
                assert_eq!(encoded.len(), 41);
            }
        }
        let mut illegal = Frame {
            kind: 13,
            from: RELAY,
            to: host,
            payload: &[0; 96],
        };
        assert!(illegal.encode(Route::Client(Phone)).is_err());
        illegal.from = phone;
        assert!(illegal.encode(Route::Forwarded(Host)).is_err());
    }

    /// W-XPEER §3.1: kinds 17 to 28 in their one direction and length; host to host only, never a phone, no session
    /// inserted into 26; the relay's own kinds only from or to the relay.
    #[test]
    fn machine_kinds_are_host_only_with_exact_lengths() {
        use Role::{Host, Phone};
        let (a, b) = ([1; 8], [3; 8]);
        let mut presence = vec![1];
        presence.extend(a);
        presence.extend([0; 16]);
        presence.extend(b"\x04Desk");
        let rows: &[(u8, Endpoint, Endpoint, &[u8], Route)] = &[
            (17, RELAY, RELAY, &[1, 1], Route::Client(Host)),
            (17, RELAY, RELAY, &[1, 0], Route::Client(Host)),
            (18, RELAY, a, &[0; 8], Route::Control(Host)),
            (19, RELAY, RELAY, &[0; 8], Route::Client(Host)),
            (20, RELAY, a, &[0; 8], Route::Control(Host)),
            (21, RELAY, a, &presence, Route::Control(Host)),
            (22, RELAY, a, &b, Route::Control(Host)),
            (23, RELAY, b, &[0; 112], Route::Client(Host)),
            (23, a, b, &[0; 112], Route::Forwarded(Host)),
            (24, a, b, &[0; 64], Route::Forwarded(Host)),
            (25, a, b, &[0; 24], Route::Forwarded(Host)),
            (26, RELAY, b, &[0; 64], Route::Client(Host)),
            (26, a, b, &[0; 64], Route::Forwarded(Host)),
            (27, a, b, &[0; 48], Route::Forwarded(Host)),
            (28, RELAY, b, &[0; MAX_CIPHERTEXT], Route::Client(Host)),
        ];
        for &(kind, from, to, payload, route) in rows {
            let frame = Frame {
                kind,
                from,
                to,
                payload,
            };
            let encoded = frame.encode(route).unwrap();
            assert!(Frame::decode(&encoded, route).is_ok(), "kind {kind}");
            // 25 and 28 are one ciphertext of variable length.
            if kind != 25 && kind != 28 {
                let mut trailing = encoded.clone();
                trailing.push(0);
                assert!(
                    Frame::decode(&trailing, route).is_err(),
                    "kind {kind} with a trailing byte"
                );
            }
            // No phone sends, receives or is sent any of them.
            for phone in [
                Route::Client(Phone),
                Route::Forwarded(Phone),
                Route::Control(Phone),
            ] {
                assert!(frame.encode(phone).is_err(), "kind {kind} for a phone");
            }
        }
        let refused: &[(u8, Endpoint, Endpoint, &[u8], Route)] = &[
            (17, RELAY, RELAY, &[2, 1], Route::Client(Host)),
            (17, RELAY, RELAY, &[1, 2], Route::Client(Host)),
            (17, RELAY, RELAY, &[1, 1, 0], Route::Client(Host)),
            (17, RELAY, b, &[1, 1], Route::Client(Host)),
            (18, RELAY, RELAY, &[0; 8], Route::Client(Host)),
            (19, RELAY, a, &[0; 8], Route::Control(Host)),
            (20, RELAY, a, &[0; 9], Route::Control(Host)),
            (22, RELAY, a, &a, Route::Control(Host)),
            (22, RELAY, a, &RELAY, Route::Control(Host)),
            (23, RELAY, RELAY, &[0; 112], Route::Client(Host)),
            (24, a, b, &[0; 48], Route::Forwarded(Host)),
            (25, a, b, &[0; 23], Route::Forwarded(Host)),
            (26, a, b, &[0; 96], Route::Forwarded(Host)),
            (27, a, a, &[0; 48], Route::Forwarded(Host)),
            (28, a, b, &[0; MAX_CIPHERTEXT + 1], Route::Forwarded(Host)),
            (29, a, b, &[0; 24], Route::Forwarded(Host)),
            (28, b, a, &[0; 24], Route::Control(Host)),
        ];
        for &(kind, from, to, payload, route) in refused {
            let frame = Frame {
                kind,
                from,
                to,
                payload,
            };
            assert!(frame.encode(route).is_err(), "kind {kind} {payload:?}");
        }
    }

    #[test]
    fn answer_digest_prefixes_each_field_by_its_length() {
        let digest = answer_digest("s", "t", "", "d", "", ["a", "b"]);
        let mut input = Vec::new();
        for field in ["s", "t", "", "d", "", "a", "b"] {
            input.extend((field.len() as u32).to_be_bytes());
            input.extend(field.as_bytes());
        }
        use sha2::Digest as _;
        assert_eq!(digest, <[u8; 32]>::from(sha2::Sha256::digest(&input)));
        // Moving a byte between fields changes the digest.
        assert_ne!(digest, answer_digest("s", "t", "d", "", "", ["a", "b"]));
        assert_ne!(digest, answer_digest("s", "t", "", "d", "", ["ab"]));
    }
}
