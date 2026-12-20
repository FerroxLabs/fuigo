use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const CHUNK_BYTES: usize = 61_440;
pub const MAX_MESSAGE: usize = 8_388_608;
pub const MAX_CIPHERTEXT: usize = CHUNK_BYTES + 7 + 16;
const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("too_large")]
    TooLarge,
    #[error("Remote transport needs a fresh handshake")]
    Rehandshake,
}

#[derive(Default)]
pub struct Fragmenter {
    next_id: u32,
}

impl Fragmenter {
    pub fn message(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, FrameError> {
        if bytes.is_empty() || bytes.len() > MAX_MESSAGE {
            return Err(FrameError::TooLarge);
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(FrameError::Rehandshake)?;
        let chunks = bytes.chunks(CHUNK_BYTES);
        let last = chunks.len() - 1;
        Ok(chunks
            .enumerate()
            .map(|(index, chunk)| {
                let mut plain = Vec::with_capacity(chunk.len() + 7);
                plain.extend(id.to_be_bytes());
                plain.extend((index as u16).to_be_bytes());
                plain.push(u8::from(index == last));
                plain.extend(chunk);
                plain
            })
            .collect())
    }
}

struct Partial {
    next_index: u16,
    started: Instant,
    bytes: Vec<u8>,
}

pub struct Reassembler {
    next_id: u32,
    partial: BTreeMap<u32, Partial>,
    cap: usize,
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::capped(MAX_MESSAGE)
    }
}

impl Reassembler {
    /// A smaller ceiling than the outer 8 MiB (W-XPEER §3.2: the smaller peer cap always wins), checked before the
    /// buffer grows.
    pub fn capped(cap: usize) -> Self {
        Self {
            next_id: 0,
            partial: BTreeMap::new(),
            cap: cap.min(MAX_MESSAGE),
        }
    }

    pub fn chunk(&mut self, now: Instant, plain: &[u8]) -> Result<Option<Vec<u8>>, FrameError> {
        let (header, bytes) = plain.split_first_chunk::<7>().ok_or(FrameError::TooLarge)?;
        let id = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let index = u16::from_be_bytes([header[4], header[5]]);
        let last = header[6];
        if id == self.next_id {
            // Used up also when refused below: a sender retries under the next id (W-REMOTE-WIRE Amendments, R-441).
            self.next_id = id.checked_add(1).ok_or(FrameError::Rehandshake)?;
            if self.partial.len() == 2 || index != 0 {
                return Err(FrameError::TooLarge);
            }
            self.partial.insert(
                id,
                Partial {
                    next_index: 0,
                    started: now,
                    bytes: Vec::new(),
                },
            );
        } else if id > self.next_id {
            return Err(FrameError::TooLarge);
        }
        let Some(partial) = self.partial.get_mut(&id) else {
            return Ok(None);
        };
        if partial.next_index != index
            || last > 1
            || bytes.is_empty()
            || bytes.len() > CHUNK_BYTES
            || (last == 0 && bytes.len() != CHUNK_BYTES)
            || partial.bytes.len() + bytes.len() > self.cap
            || now.saturating_duration_since(partial.started) >= DEADLINE
        {
            self.partial.remove(&id);
            return Err(FrameError::TooLarge);
        }
        partial.bytes.extend_from_slice(bytes);
        partial.next_index += 1;
        if last == 1 {
            return Ok(self.partial.remove(&id).map(|partial| partial.bytes));
        }
        Ok(None)
    }

    /// Each expired id returns one `too_large` to the sender.
    pub fn expire(&mut self, now: Instant) -> usize {
        let before = self.partial.len();
        self.partial
            .retain(|_, partial| now.saturating_duration_since(partial.started) < DEADLINE);
        before - self.partial.len()
    }
}

#[cfg(test)]
#[path = "tests/frame.rs"]
mod tests;
