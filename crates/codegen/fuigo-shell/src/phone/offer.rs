use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use zeroize::Zeroize as _;

const FRAGMENT: &str = "/#pair=";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Invalid or expired Fuigo Remote offer")]
pub struct InvalidOffer;

pub struct Offer {
    pub id: [u8; 16],
    psk: [u8; 32],
    pub expires: u64,
    pub host_static: [u8; 32],
    pub host_endpoint: [u8; 8],
    pub machine_label: String,
}

pub(super) fn valid_label(label: &str) -> bool {
    (1..=128).contains(&label.len()) && !label.chars().any(char::is_control)
}

/// A name a phone or machine brings to a new pairing: a valid label with no bidi control, so it cannot reorder the
/// text it is shown in. Stored rows keep `valid_label`, so a name saved before this check never breaks the file.
pub(super) fn valid_device_name(label: &str) -> bool {
    valid_label(label) && !label.contains(fuigo_peer::BIDI_CONTROLS)
}

impl Offer {
    pub fn new(
        now: u64,
        host_static: [u8; 32],
        host_endpoint: [u8; 8],
        machine_label: String,
    ) -> Result<Self, InvalidOffer> {
        if host_endpoint == [0; 8] || !valid_label(&machine_label) {
            return Err(InvalidOffer);
        }
        Ok(Self {
            id: super::keys::random().map_err(|_| InvalidOffer)?,
            psk: super::keys::random().map_err(|_| InvalidOffer)?,
            expires: now.checked_add(120).ok_or(InvalidOffer)?,
            host_static,
            host_endpoint,
            machine_label,
        })
    }

    pub(super) fn psk(&self) -> &[u8; 32] {
        &self.psk
    }

    /// The offer as a phone reads it from the link, for the pager's tests of its wiring: a test build has no relay to
    /// write a link for.
    #[cfg(feature = "test-support")]
    pub fn scanned(&self) -> Self {
        Self {
            id: self.id,
            psk: self.psk,
            expires: self.expires,
            host_static: self.host_static,
            host_endpoint: self.host_endpoint,
            machine_label: self.machine_label.clone(),
        }
    }

    pub fn link(&self, config: &super::RemoteConfig) -> Result<String, InvalidOffer> {
        self.link_with_pins(
            config.pairing_page().ok_or(InvalidOffer)?,
            super::RELAY_URL.ok_or(InvalidOffer)?,
        )
    }

    pub(super) fn link_with_pins(
        &self,
        compiled_page: &str,
        compiled_relay: &str,
    ) -> Result<String, InvalidOffer> {
        let bytes = self.encode(compiled_relay)?;
        Ok(format!(
            "{compiled_page}{FRAGMENT}{}",
            URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    fn encode(&self, relay: &str) -> Result<Vec<u8>, InvalidOffer> {
        if relay.is_empty()
            || !relay.is_ascii()
            || !valid_label(&self.machine_label)
            || self.host_endpoint == [0; 8]
        {
            return Err(InvalidOffer);
        }
        let length = u16::try_from(relay.len()).map_err(|_| InvalidOffer)?;
        let mut bytes = vec![1];
        bytes.extend(self.id);
        bytes.extend(self.psk);
        bytes.extend(self.expires.to_be_bytes());
        bytes.extend(self.host_static);
        bytes.extend(self.host_endpoint);
        bytes.extend(length.to_be_bytes());
        bytes.extend(relay.as_bytes());
        bytes.push(self.machine_label.len() as u8);
        bytes.extend(self.machine_label.as_bytes());
        Ok(bytes)
    }

    pub fn from_link(link: &str, now: u64) -> Result<Self, InvalidOffer> {
        Self::from_link_with_pins(
            link,
            super::page_origin().ok_or(InvalidOffer)?,
            super::RELAY_URL.ok_or(InvalidOffer)?,
            now,
        )
    }

    pub(super) fn from_link_with_pins(
        link: &str,
        compiled_page: &str,
        compiled_relay: &str,
        now: u64,
    ) -> Result<Self, InvalidOffer> {
        let encoded = link
            .strip_prefix(compiled_page)
            .and_then(|tail| tail.strip_prefix(FRAGMENT))
            .ok_or(InvalidOffer)?;
        let limit = (100 + compiled_relay.len() + 128).div_ceil(3) * 4;
        if encoded.len() > limit || compiled_relay.is_empty() || !compiled_relay.is_ascii() {
            return Err(InvalidOffer);
        }
        let decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| InvalidOffer)?;
        if URL_SAFE_NO_PAD.encode(&decoded) != encoded {
            return Err(InvalidOffer);
        }
        let mut bytes = decoded.as_slice();
        if take::<1>(&mut bytes)? != [1] {
            return Err(InvalidOffer);
        }
        let id = take(&mut bytes)?;
        let psk = take(&mut bytes)?;
        let expires = u64::from_be_bytes(take(&mut bytes)?);
        let host_static = take(&mut bytes)?;
        let host_endpoint = take(&mut bytes)?;
        let relay_len = usize::from(u16::from_be_bytes(take(&mut bytes)?));
        let (relay, mut tail) = bytes.split_at_checked(relay_len).ok_or(InvalidOffer)?;
        let label_len = usize::from(take::<1>(&mut tail)?[0]);
        let label = std::str::from_utf8(tail).map_err(|_| InvalidOffer)?;
        if expires <= now
            || host_endpoint == [0; 8]
            || relay != compiled_relay.as_bytes()
            || tail.len() != label_len
            || !valid_label(label)
        {
            return Err(InvalidOffer);
        }
        Ok(Self {
            id,
            psk,
            expires,
            host_static,
            host_endpoint,
            machine_label: label.to_owned(),
        })
    }
}

impl Drop for Offer {
    fn drop(&mut self) {
        self.psk.zeroize();
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], InvalidOffer> {
    let (value, rest) = bytes.split_first_chunk().ok_or(InvalidOffer)?;
    *bytes = rest;
    Ok(*value)
}
