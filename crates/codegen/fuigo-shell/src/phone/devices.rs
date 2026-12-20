use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::store;

const DEVICES: &str = "devices.json";
/// The per-account pairing high-water marks, saved on their own before an increase is acknowledged.
const MARKS: &str = "pairing_marks.json";
pub(super) const LOCK: &str = "devices.lock";

pub const READ_ONLY_MESSAGE: &str = "Run Fuigo outside the sandbox to change local devices. To disconnect every phone now, use Unpair all phones in Murage Remote.";

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PushSub {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub vapid_private_key: String,
    pub sub: Uuid,
    pub session_hash: String,
    pub registration_id: String,
    pub login_generation: u64,
}

#[derive(Deserialize, Serialize)]
pub struct Device {
    pub sub: Uuid,
    pub device_id: String,
    pub name: String,
    pub x25519_pub: [u8; 32],
    #[serde(with = "decimal_counter")]
    pub pairing_counter: u64,
    pub paired_unix: u64,
    pub last_seen_unix: u64,
    pub push: Option<PushSub>,
    /// Written by [`DeviceStore::pair_confirmed`] after the terminal's typed-code confirmation, bound to this
    /// machine's host key: a row planted in `devices.json` without it is never usable.
    pub confirmation: String,
}

pub struct DeviceStore {
    pub(super) root: PathBuf,
    devices: Vec<Device>,
    revision: Option<Revision>,
}

#[derive(PartialEq, Eq)]
struct Revision {
    modified: std::time::SystemTime,
    size: u64,
    dev: u64,
    ino: u64,
}

impl Revision {
    fn of(file: &File) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = file.metadata().ok()?;
            Some(Self {
                modified: meta.modified().ok()?,
                size: meta.len(),
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            None
        }
    }
}

impl DeviceStore {
    pub fn new(fuigo_home: &Path) -> Self {
        Self {
            root: fuigo_home.join(fuigo_config::REMOTE_PAIRING_DIR),
            devices: Vec::new(),
            revision: None,
        }
    }

    /// Check the current file at each authorization boundary. Any invalid store revokes all devices.
    pub fn devices(&mut self) -> &[Device] {
        let Ok(file) = store::read_file(&self.root, DEVICES) else {
            self.revision = None;
            self.devices.clear();
            return &self.devices;
        };
        let revision = Revision::of(&file);
        if revision.is_none() || self.revision != revision {
            match serde_json::from_reader(io::BufReader::new(file)) {
                Ok(devices) => {
                    self.devices = devices;
                    for push in self
                        .devices
                        .iter()
                        .filter_map(|device| device.push.as_ref())
                    {
                        fuigo_secrets::sent_credentials::record(&push.auth);
                        fuigo_secrets::sent_credentials::record(&push.vapid_private_key);
                    }
                    self.revision = revision;
                }
                Err(_) => {
                    self.devices.clear();
                    self.revision = None;
                }
            }
        }
        &self.devices
    }

    /// The rows this machine's host key confirmed (R-396(2)); without a readable key there are none.
    pub fn confirmed_devices(&mut self, host: Option<&super::keys::StaticKey>) -> Vec<&Device> {
        let Some(host) = host else {
            return Vec::new();
        };
        self.devices()
            .iter()
            .filter(|device| confirmed(host, device))
            .collect()
    }

    pub fn paired_key(
        &mut self,
        sub: Uuid,
        device_id: &[u8; 16],
        counters: &PairingCounters,
        host: &super::keys::StaticKey,
    ) -> Option<[u8; 32]> {
        // Another process may have saved a higher mark since this one loaded its counters.
        let saved = self.read_marks().ok()?.get(&sub).copied().unwrap_or(0);
        self.devices()
            .iter()
            .find(|device| {
                device.sub == sub
                    && device.pairing_counter >= saved
                    && counters.is_current(sub, device.pairing_counter)
                    && super::keys::key_id(&device.x25519_pub) == *device_id
                    && confirmed(host, device)
            })
            .map(|device| device.x25519_pub)
    }

    fn read_marks(&self) -> io::Result<HashMap<Uuid, u64>> {
        read_marks_file(&self.root, MARKS)
    }

    /// Save the raised mark on its own, then drop the rows below it, under the stable lock.
    fn save_mark(&self, sub: Uuid, value: u64) -> io::Result<()> {
        self.check_writable()?;
        let _lock = store::lock(&self.root, LOCK)?;
        let mark = save_marks_file(&self.root, MARKS, sub, value)?;
        let mut devices: Vec<Device> = match store::read_file(&self.root, DEVICES) {
            Ok(file) => serde_json::from_reader(io::BufReader::new(file))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let before = devices.len();
        devices.retain(|device| device.sub != sub || device.pairing_counter >= mark);
        if devices.len() == before {
            return Ok(());
        }
        store::replace(&self.root, DEVICES, |file| {
            Ok(serde_json::to_writer(file, &devices)?)
        })
    }

    /// Phones or machines of another account: both kinds are cleared explicitly before the subject changes.
    pub(super) fn has_other_subject(&self, sub: Uuid) -> super::auth::Result<bool> {
        // A damaged peers.json is no paired machine and blocks no sign-in (R-444 (2)); Unpair all machines removes it.
        if let Ok(Some(peers)) = read_peer_file(&self.root)
            && peers.sub != sub
        {
            return Ok(true);
        }
        match store::read_file(&self.root, DEVICES) {
            Ok(file) => {
                let devices: Vec<Device> = serde_json::from_reader(io::BufReader::new(file))
                    .map_err(|_| super::auth::AuthError::Storage)?;
                Ok(devices.iter().any(|device| device.sub != sub))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(super::auth::AuthError::Storage),
        }
    }

    pub fn check_writable(&self) -> io::Result<()> {
        check_root_writable(&self.root)
    }

    /// Pager mutations reread under the stable lock. Keep corrupt stores intact for recovery.
    fn edit<T>(&self, edit: impl FnOnce(&mut Vec<Device>) -> io::Result<T>) -> io::Result<T> {
        self.check_writable()?;
        let _lock = store::lock(&self.root, LOCK)?;
        let mut devices = match store::read_file(&self.root, DEVICES) {
            Ok(file) => serde_json::from_reader(io::BufReader::new(file))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let result = edit(&mut devices)?;
        store::replace(&self.root, DEVICES, |file| {
            Ok(serde_json::to_writer(file, &devices)?)
        })?;
        Ok(result)
    }

    // The pager supplies a device only after the terminal's typed-code confirmation.
    pub fn pair_confirmed(
        &self,
        mut device: Device,
        counter: &PairingCounters,
        host: &super::keys::StaticKey,
    ) -> io::Result<()> {
        self.edit(|devices| {
            // Another process may have unpaired all and saved a higher mark since `counter` was loaded.
            let saved = self.read_marks()?.get(&device.sub).copied().unwrap_or(0);
            if saved > device.pairing_counter
                || !counter.is_current(device.sub, device.pairing_counter)
                || devices.iter().any(|other| {
                    other.sub == device.sub && other.pairing_counter > device.pairing_counter
                })
            {
                return Err(io::Error::other("Remote pairing counter changed"));
            }
            if devices.iter().any(|other| {
                other.device_id == device.device_id && other.x25519_pub != device.x25519_pub
            }) {
                return Err(io::Error::other("Remote device ID collision"));
            }
            if devices.iter().any(|other| other.sub != device.sub) {
                return Err(io::Error::other(
                    "Clear local pairings before switching the signed-in Murage account",
                ));
            }
            // A key a machine pairing uses (this machine's own peer key or a pinned one) is never a phone. Read under
            // the shared lock; a damaged peers.json pins no machine and is removed unread before any machine pairs
            // again (R-444 (2)), so it never blocks a phone.
            let peers = read_peer_file(&self.root);
            if let Ok(Some(peers)) = peers
                && (super::keys::PeerKey::from_bytes(peers.peer_static_private).public()
                    == device.x25519_pub
                    || peers
                        .peers
                        .iter()
                        .any(|row| row.peer_static_public == device.x25519_pub))
            {
                return Err(io::Error::other("Remote device ID collision"));
            }
            device.push = None;
            device.confirmation = confirmation(host, &device);
            devices.retain(|other| {
                other.sub == device.sub
                    && other.pairing_counter == device.pairing_counter
                    && other.device_id != device.device_id
                    && other.x25519_pub != device.x25519_pub
            });
            devices.push(device);
            Ok(())
        })
    }

    pub fn revoke(&self, sub: Uuid, device_id: &str) -> io::Result<()> {
        use base64::Engine as _;
        self.edit(|devices| {
            // Compare on the id the key gives, as `paired_key` does, so an edited `device_id` cannot survive.
            devices.retain(|device| {
                let id = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(super::keys::key_id(&device.x25519_pub));
                device.sub != sub || (device.device_id != device_id && id != device_id)
            });
            Ok(())
        })
    }

    /// Observe the relay's counter for `sub`. Acknowledge the state only on `Current` or `Increased`.
    /// A host that cannot save the mark still refuses the older phones, but reports `Unsaved` and retries the save on
    /// the next observation.
    pub fn observe_counter(
        &mut self,
        counters: &mut PairingCounters,
        sub: Uuid,
        value: u64,
    ) -> CounterObservation {
        let observed = counters.observe(sub, value);
        let retry = observed == CounterObservation::Current && counters.unsaved.contains(&sub);
        if observed != CounterObservation::Increased && !retry {
            return observed;
        }
        match self.save_mark(sub, value) {
            Ok(()) => {
                counters.unsaved.remove(&sub);
                CounterObservation::Increased
            }
            Err(_) => {
                tracing::warn!(
                    "Remote pairing mark could not be saved; the unpair is not acknowledged"
                );
                counters.unsaved.insert(sub);
                CounterObservation::Unsaved
            }
        }
    }

    pub fn prune(&self, now: u64, ttl_days: u32) -> io::Result<()> {
        let ttl = u64::from(ttl_days) * 86_400;
        self.edit(|devices| {
            devices.retain(|device| now.saturating_sub(device.last_seen_unix) < ttl);
            Ok(())
        })
    }

    /// Record a phone's authenticated contact, so [`DeviceStore::prune`] counts from its last use. The confirmation
    /// does not cover `last_seen_unix`.
    pub fn touch(&self, device: &[u8; 16], now: u64) -> io::Result<()> {
        self.edit(|devices| {
            for row in devices
                .iter_mut()
                .filter(|row| super::keys::key_id(&row.x25519_pub) == *device)
            {
                row.last_seen_unix = row.last_seen_unix.max(now);
            }
            Ok(())
        })
    }
}

impl DeviceStore {
    /// How many rows admit a phone now: this account, a counter equal to the mark (also the saved one) and the
    /// confirmation bound to this host key. An unreadable mark admits none, as in [`DeviceStore::paired_key`].
    pub fn qualifying(
        &mut self,
        sub: Uuid,
        counters: &PairingCounters,
        host: &super::keys::StaticKey,
    ) -> usize {
        let Ok(marks) = self.read_marks() else {
            return 0;
        };
        let saved = marks.get(&sub).copied().unwrap_or(0);
        self.devices()
            .iter()
            .filter(|device| {
                device.sub == sub
                    && device.pairing_counter >= saved
                    && counters.is_current(sub, device.pairing_counter)
                    && confirmed(host, device)
            })
            .count()
    }

    /// Set `push` on the confirmed row of `sub` whose key gives `device`, replacing any earlier registration (W-REMOTE
    /// 3.5). The pager supplies the subject, session hash and login generation from the authenticated tunnel.
    pub fn register_push(&self, device: &[u8; 16], push: PushSub) -> io::Result<()> {
        self.edit(|devices| {
            let row = devices
                .iter_mut()
                .find(|row| row.sub == push.sub && super::keys::key_id(&row.x25519_pub) == *device)
                .ok_or_else(|| io::Error::other("Remote device is not paired"))?;
            row.push = Some(push);
            Ok(())
        })
    }

    /// Clear `device`'s registration only if it is `registration_id`: a delayed unregister never clears a newer one.
    pub fn unregister_push(
        &self,
        sub: Uuid,
        device: &[u8; 16],
        registration_id: &str,
    ) -> io::Result<()> {
        self.edit(|devices| {
            for row in devices
                .iter_mut()
                .filter(|row| row.sub == sub && super::keys::key_id(&row.x25519_pub) == *device)
            {
                if row
                    .push
                    .as_ref()
                    .is_some_and(|push| push.registration_id == registration_id)
                {
                    row.push = None;
                }
            }
            Ok(())
        })
    }

    /// The push service said 404 or 410: drop that registration wherever it is.
    pub fn drop_push(&self, registration_id: &str) -> io::Result<()> {
        self.edit(|devices| {
            for row in devices.iter_mut() {
                if row
                    .push
                    .as_ref()
                    .is_some_and(|push| push.registration_id == registration_id)
                {
                    row.push = None;
                }
            }
            Ok(())
        })
    }

    /// Retire the push registrations of blocked sessions (wire: HOST_STATE and SESSION_REMOVED) before the host sends
    /// anything. A read-only store keeps them on disk; the link's in-memory block list still refuses those sessions.
    pub fn retire_push(&mut self, blocked: &[[u8; 32]]) {
        use base64::Engine as _;
        let hashes: Vec<String> = blocked
            .iter()
            .map(|hash| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash))
            .collect();
        let retired = |device: &Device| {
            device
                .push
                .as_ref()
                .is_some_and(|push| hashes.contains(&push.session_hash))
        };
        if !self.devices().iter().any(retired) {
            return;
        }
        let edited = self.edit(|devices| {
            for device in devices.iter_mut().filter(|device| retired(device)) {
                device.push = None;
            }
            Ok(())
        });
        if edited.is_err() {
            tracing::warn!("Remote push registrations of a removed session could not be retired");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CounterObservation {
    Current,
    Increased,
    /// Raised in memory, but the mark could not be saved: never acknowledge.
    Unsaved,
    Regressed,
}

#[derive(Default)]
pub struct PairingCounters {
    marks: HashMap<Uuid, u64>,
    unsaved: HashSet<Uuid>,
}

impl PairingCounters {
    /// Seed from the saved high-water mark and `devices.json`, whichever is higher.
    pub fn load(store: &mut DeviceStore) -> Self {
        let mut counters = Self::default();
        match store.read_marks() {
            Ok(marks) => {
                counters.marks = marks;
            }
            // An unreadable mark admits no phone: `paired_key` refuses every row until it is readable again.
            Err(_) => tracing::warn!("Remote pairing marks are unreadable"),
        }
        counters.seed(store.devices());
        counters
    }

    pub fn seed(&mut self, devices: &[Device]) {
        for device in devices {
            let mark = self.marks.entry(device.sub).or_default();
            *mark = (*mark).max(device.pairing_counter);
        }
    }

    #[must_use]
    pub fn observe(&mut self, sub: Uuid, value: u64) -> CounterObservation {
        use std::cmp::Ordering::*;
        let mark = self.marks.entry(sub).or_default();
        match value.cmp(mark) {
            Less => {
                tracing::warn!("Remote relay reported a regressing pairing counter");
                CounterObservation::Regressed
            }
            Equal => CounterObservation::Current,
            Greater => {
                *mark = value;
                CounterObservation::Increased
            }
        }
    }

    /// The highest pairing counter seen for `sub` (0 before any).
    pub fn mark(&self, sub: Uuid) -> u64 {
        self.marks.get(&sub).copied().unwrap_or(0)
    }

    pub fn is_current(&self, sub: Uuid, value: u64) -> bool {
        self.marks.get(&sub) == Some(&value)
    }
}

/// HMAC-SHA256 keyed by the host key from its own file under `domain`, never by a key the store itself holds.
fn host_mac(host: &super::keys::StaticKey, domain: &[u8]) -> hmac::Hmac<sha2::Sha256> {
    use hmac::Mac as _;
    use sha2::Digest as _;
    let key = sha2::Sha256::new()
        .chain_update(domain)
        .chain_update(host.private())
        .finalize();
    // HMAC zero-pads a key shorter than the block, so a padded block keys it exactly as `new_from_slice` would.
    let mut block = hmac::digest::Key::<hmac::Hmac<sha2::Sha256>>::default();
    block[..key.len()].copy_from_slice(&key);
    <hmac::Hmac<sha2::Sha256> as hmac::digest::KeyInit>::new(&block)
}

fn confirmation_mac(host: &super::keys::StaticKey, device: &Device) -> hmac::Hmac<sha2::Sha256> {
    use hmac::Mac as _;
    let mut mac = host_mac(host, b"fuigo-remote/pairing-confirmation/1");
    mac.update(device.sub.as_bytes());
    mac.update(&(device.device_id.len() as u64).to_be_bytes());
    mac.update(device.device_id.as_bytes());
    mac.update(&device.x25519_pub);
    mac.update(&device.pairing_counter.to_be_bytes());
    mac
}

fn confirmation(host: &super::keys::StaticKey, device: &Device) -> String {
    use base64::Engine as _;
    use hmac::Mac as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(confirmation_mac(host, device).finalize().into_bytes())
}

fn confirmed(host: &super::keys::StaticKey, device: &Device) -> bool {
    verify(confirmation_mac(host, device), &device.confirmation)
}

fn verify(mac: hmac::Hmac<sha2::Sha256>, tag: &str) -> bool {
    use base64::Engine as _;
    use hmac::Mac as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(tag)
        .is_ok_and(|tag| mac.verify_slice(&tag).is_ok())
}

// --- Machines (W-XPEER §§2.2, 2.4, 6): a store, key, counter and lock order of their own. ---

const PEERS: &str = "peers.json";
/// The per-account peer high-water marks, saved on their own before an increase is acknowledged (R-396 for machines).
const PEER_MARKS: &str = "peer_marks.json";

/// Shown when peers.json cannot be read: no machine is paired until Unpair all machines removes it (R-444 (2)).
pub const DAMAGED_PEERS_MESSAGE: &str =
    "The list of paired machines is damaged. Use Unpair all machines, then pair again.";
/// Shown when devices.json cannot be read while a machine pairs: its keys cannot be checked against the new pin.
pub const DAMAGED_DEVICES_MESSAGE: &str = "The list of paired phones is damaged, so this machine cannot be paired. Use Unpair all phones first.";

/// One paired machine (W-XPEER §6). `deliver_without_asking` starts false and only [`PeerStore::set_choice`] changes it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerRow {
    #[serde(with = "b64")]
    pub machine_id: [u8; 16],
    #[serde(with = "b64")]
    pub peer_static_public: [u8; 32],
    #[serde(with = "b64")]
    pub pair_ref: [u8; 16],
    pub label: String,
    #[serde(with = "decimal_counter")]
    pub peer_pairing_counter: u64,
    pub paired_unix: u64,
    pub last_seen_unix: u64,
    pub deliver_without_asking: bool,
    /// R-444 (1): HMAC by this machine's host key over every field but `last_seen_unix`, written only by
    /// [`PeerStore::pair_confirmed`] and [`PeerStore::set_choice`]. A row without a valid one is not paired.
    pub confirmation: String,
}

/// R-444 (1): the row's fields that matter, bound to the account and this machine's own peer key, so a row planted,
/// edited (the choice included) or copied from another machine's file never verifies.
fn peer_confirmation_mac(
    host: &super::keys::StaticKey,
    sub: Uuid,
    own: &[u8; 32],
    row: &PeerRow,
) -> hmac::Hmac<sha2::Sha256> {
    use hmac::Mac as _;
    let mut mac = host_mac(host, b"fuigo-xpeer/pairing-confirmation/1");
    mac.update(sub.as_bytes());
    mac.update(own);
    mac.update(&row.machine_id);
    mac.update(&row.peer_static_public);
    mac.update(&row.pair_ref);
    mac.update(&(row.label.len() as u64).to_be_bytes());
    mac.update(row.label.as_bytes());
    mac.update(&row.peer_pairing_counter.to_be_bytes());
    mac.update(&row.paired_unix.to_be_bytes());
    mac.update(&[u8::from(row.deliver_without_asking)]);
    mac
}

impl PeerFile {
    fn own_public(&self) -> [u8; 32] {
        super::keys::PeerKey::from_bytes(self.peer_static_private).public()
    }

    fn confirm(&self, host: &super::keys::StaticKey, row: &mut PeerRow) {
        use base64::Engine as _;
        use hmac::Mac as _;
        row.confirmation = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            peer_confirmation_mac(host, self.sub, &self.own_public(), row)
                .finalize()
                .into_bytes(),
        );
    }

    fn confirmed(&self, host: &super::keys::StaticKey, row: &PeerRow) -> bool {
        verify(
            peer_confirmation_mac(host, self.sub, &self.own_public(), row),
            &row.confirmation,
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerFile {
    v: u8,
    sub: Uuid,
    role: String,
    #[serde(with = "b64")]
    peer_static_private: [u8; 32],
    peers: Vec<PeerRow>,
}

impl Drop for PeerFile {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.peer_static_private.zeroize();
    }
}

impl PeerFile {
    /// Parse and check the whole file: version, role, one subject, valid labels, no duplicate machine, key or
    /// reference, no row that is this machine's own key. Anything else is not a peer store.
    fn parse(bytes: &[u8]) -> io::Result<Self> {
        let file: Self = serde_json::from_slice(bytes).map_err(|_| invalid_peers())?;
        let own = super::keys::PeerKey::from_bytes(file.peer_static_private).public();
        let mut machines = HashSet::new();
        let mut keys = HashSet::new();
        let mut refs = HashSet::new();
        let valid = file.v == 1
            && file.role == "peer"
            && file.peers.iter().all(|row| {
                super::offer::valid_label(&row.label)
                    && row.peer_static_public != own
                    && machines.insert(row.machine_id)
                    && keys.insert(row.peer_static_public)
                    && refs.insert(row.pair_ref)
            });
        if !valid {
            return Err(invalid_peers());
        }
        Ok(file)
    }

    fn to_bytes(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }
}

fn invalid_peers() -> io::Error {
    io::Error::other("Remote machine store is invalid")
}

/// What a tunnel needs of one paired machine, read at an authorization boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerPin {
    pub machine_id: [u8; 16],
    pub peer_static_public: [u8; 32],
    pub pair_ref: [u8; 16],
    pub label: String,
    pub counter: u64,
    pub deliver_without_asking: bool,
}

impl From<&PeerRow> for PeerPin {
    fn from(row: &PeerRow) -> Self {
        Self {
            machine_id: row.machine_id,
            peer_static_public: row.peer_static_public,
            pair_ref: row.pair_ref,
            label: row.label.clone(),
            counter: row.peer_pairing_counter,
            deliver_without_asking: row.deliver_without_asking,
        }
    }
}

/// The machine counter K, kept apart from the phone counter so neither can stand in for the other. Same rule as
/// phones: only rows equal to the mark qualify; the relay alone sets K (R-405 applied to machines), so a lower relay
/// value is a regression and a higher one ends every older pairing.
#[derive(Default)]
pub struct PeerCounters(PairingCounters);

impl PeerCounters {
    /// Seed from the saved peer mark and the rows of `peers.json` this host key confirmed, whichever is higher: a
    /// planted row cannot raise K and push the real ones out.
    pub fn load(store: &mut PeerStore, host: &super::keys::StaticKey) -> Self {
        let mut counters = Self::default();
        match store.read_marks() {
            Ok(marks) => counters.0.marks = marks,
            Err(_) => tracing::warn!("Remote machine marks are unreadable"),
        }
        if let Some(current) = store.current() {
            let mark = counters.0.marks.entry(current.sub).or_default();
            for row in current.rows {
                if verify(
                    peer_confirmation_mac(host, current.sub, &current.own, row),
                    &row.confirmation,
                ) {
                    *mark = (*mark).max(row.peer_pairing_counter);
                }
            }
        }
        counters
    }

    /// Tests only: production raises K through [`PeerStore::observe_counter`], which saves the mark first.
    #[cfg(test)]
    #[must_use]
    pub fn observe(&mut self, sub: Uuid, value: u64) -> CounterObservation {
        self.0.observe(sub, value)
    }

    pub fn is_current(&self, sub: Uuid, value: u64) -> bool {
        self.0.is_current(sub, value)
    }
}

pub struct PeerStore {
    root: PathBuf,
    /// The subject, this machine's own peer public key and the rows of the last good read.
    cached: Option<(Uuid, [u8; 32], Vec<PeerRow>)>,
    revision: Option<Revision>,
}

/// The rows of one read of peers.json with what their confirmations are bound to.
struct PeerRows<'a> {
    sub: Uuid,
    own: [u8; 32],
    rows: &'a [PeerRow],
}

impl PeerStore {
    pub fn new(fuigo_home: &Path) -> Self {
        Self {
            root: fuigo_home.join(fuigo_config::REMOTE_PAIRING_DIR),
            cached: None,
            revision: None,
        }
    }

    /// Reread on any change of the file, at each authorization boundary. Missing, empty, unreadable or malformed means
    /// zero grants (W-XPEER §2.4).
    fn current(&mut self) -> Option<PeerRows<'_>> {
        let Ok(mut file) = store::read_file(&self.root, PEERS) else {
            self.cached = None;
            self.revision = None;
            return None;
        };
        let revision = Revision::of(&file);
        if revision.is_none() || self.revision != revision {
            let mut bytes = Vec::new();
            let parsed = io::Read::read_to_end(&mut file, &mut bytes)
                .ok()
                .and_then(|_| PeerFile::parse(&bytes).ok());
            bytes.iter_mut().for_each(|byte| *byte = 0);
            match parsed {
                Some(mut parsed) => {
                    let own = parsed.own_public();
                    self.cached = Some((parsed.sub, own, std::mem::take(&mut parsed.peers)));
                    self.revision = revision;
                }
                None => {
                    self.cached = None;
                    self.revision = None;
                }
            }
        }
        self.cached.as_ref().map(|(sub, own, rows)| PeerRows {
            sub: *sub,
            own: *own,
            rows: rows.as_slice(),
        })
    }

    /// Whether peers.json exists but cannot be read: no machine is paired, and pairing one says so and offers
    /// Unpair all machines ([`DAMAGED_PEERS_MESSAGE`], R-444 (2)).
    pub fn damaged(&self) -> bool {
        self.read_file().is_err()
    }

    /// The account this machine store belongs to (`None`: no store yet). A damaged store is an error. R-456: the
    /// pager's `/remote revoke --peer all` compares it with the signed-in account and clears another account's store.
    pub fn subject(&self) -> io::Result<Option<Uuid>> {
        Ok(self.read_file()?.map(|file| file.sub))
    }

    /// The rows that admit a machine now: this account, a counter equal to the mark (also the saved one), and the
    /// confirmation of this machine's host key (R-444 (1)).
    pub fn qualifying(
        &mut self,
        sub: Uuid,
        counters: &PeerCounters,
        host: &super::keys::StaticKey,
    ) -> Vec<PeerPin> {
        let Ok(marks) = self.read_marks() else {
            return Vec::new();
        };
        let saved = marks.get(&sub).copied().unwrap_or(0);
        match self.current() {
            Some(current) if current.sub == sub => current
                .rows
                .iter()
                .filter(|row| {
                    row.peer_pairing_counter >= saved
                        && counters.is_current(sub, row.peer_pairing_counter)
                        && verify(
                            peer_confirmation_mac(host, sub, &current.own, row),
                            &row.confirmation,
                        )
                })
                .map(PeerPin::from)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Every row of this account's store, each with whether it qualifies now (the check of [`Self::qualifying`]).
    /// No private key is returned. R-456: the Machines screen shows the others as "Pairing incomplete" and removes
    /// them with [`Self::revoke`].
    pub fn rows(
        &mut self,
        sub: Uuid,
        counters: &PeerCounters,
        host: &super::keys::StaticKey,
    ) -> Vec<(PeerPin, bool)> {
        let saved = self
            .read_marks()
            .ok()
            .map(|marks| marks.get(&sub).copied().unwrap_or(0));
        match self.current() {
            Some(current) if current.sub == sub => current
                .rows
                .iter()
                .map(|row| {
                    let qualifies = saved.is_some_and(|saved| {
                        row.peer_pairing_counter >= saved
                            && counters.is_current(sub, row.peer_pairing_counter)
                            && verify(
                                peer_confirmation_mac(host, sub, &current.own, row),
                                &row.confirmation,
                            )
                    });
                    (PeerPin::from(row), qualifies)
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The unique qualifying pin for machine `machine_id` (W-XPEER §3.1: select the KK pin by subject and M).
    pub fn pin(
        &mut self,
        sub: Uuid,
        counters: &PeerCounters,
        host: &super::keys::StaticKey,
        machine_id: &[u8; 16],
    ) -> Option<PeerPin> {
        let mut found = self
            .qualifying(sub, counters, host)
            .into_iter()
            .filter(|pin| pin.machine_id == *machine_id);
        let pin = found.next()?;
        found.next().is_none().then_some(pin)
    }

    /// This machine's peer key for `sub`, if one was saved by a confirmed pairing.
    pub fn local_key(&self, sub: Uuid) -> io::Result<Option<super::keys::PeerKey>> {
        Ok(self
            .read_file()?
            .filter(|file| file.sub == sub)
            .map(|file| super::keys::PeerKey::from_bytes(file.peer_static_private)))
    }

    fn read_file(&self) -> io::Result<Option<PeerFile>> {
        read_peer_file(&self.root)
    }

    fn read_marks(&self) -> io::Result<HashMap<Uuid, u64>> {
        read_marks_file(&self.root, PEER_MARKS)
    }

    pub fn check_writable(&self) -> io::Result<()> {
        check_root_writable(&self.root)
    }

    /// Pager mutations reread under the lock the phone store uses. A damaged store stays on disk for recovery.
    fn edit<T>(&self, edit: impl FnOnce(&mut Option<PeerFile>) -> io::Result<T>) -> io::Result<T> {
        self.check_writable()?;
        let _lock = store::lock(&self.root, LOCK)?;
        let mut file = self
            .read_file()
            .map_err(|_| io::Error::other(DAMAGED_PEERS_MESSAGE))?;
        let result = edit(&mut file)?;
        match file {
            Some(file) => {
                let mut bytes = file.to_bytes()?;
                let saved =
                    store::replace(&self.root, PEERS, |out| io::Write::write_all(out, &bytes));
                bytes.iter_mut().for_each(|byte| *byte = 0);
                saved?;
            }
            None => {
                store::remove(&self.root, PEERS)?;
                store::sync_directory(&self.root)?;
            }
        }
        Ok(result)
    }

    /// Save a machine after both terminals confirmed (W-XPEER §2.2 step 5). The pager passes the key it held in memory
    /// for this attempt; a store that meanwhile got another key or another account aborts the attempt. The new row
    /// always starts with `deliver_without_asking` off.
    pub fn pair_confirmed(
        &self,
        mut row: PeerRow,
        sub: Uuid,
        key: &super::keys::PeerKey,
        counters: &PeerCounters,
        host: &super::keys::StaticKey,
    ) -> io::Result<()> {
        let own_machine = super::keys::key_id(&host.public());
        let own_key = key.public();
        if row.machine_id == own_machine
            || row.peer_static_public == own_key
            || row.peer_static_public == host.public()
            || own_key == host.public()
            || !super::offer::valid_label(&row.label)
        {
            return Err(io::Error::other("Remote machine pairing refused"));
        }
        row.deliver_without_asking = false;
        self.edit(|file| {
            // A key in use by a phone of this machine is never a machine pin, and the other way round: read under the
            // shared lock, and a phone list that cannot be read refuses (REVIEW-1 note 4).
            let phones: Vec<Device> = match store::read_file(&self.root, DEVICES) {
                Ok(file) => serde_json::from_reader(io::BufReader::new(file))
                    .map_err(|_| io::Error::other(DAMAGED_DEVICES_MESSAGE))?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(_) => return Err(io::Error::other(DAMAGED_DEVICES_MESSAGE)),
            };
            if phones.iter().any(|phone| {
                phone.x25519_pub == row.peer_static_public || phone.x25519_pub == own_key
            }) {
                return Err(io::Error::other("Remote machine pairing refused"));
            }
            let saved = self.read_marks()?.get(&sub).copied().unwrap_or(0);
            if saved > row.peer_pairing_counter
                || !counters.is_current(sub, row.peer_pairing_counter)
            {
                return Err(io::Error::other("Remote machine counter changed"));
            }
            let file = file.get_or_insert_with(|| PeerFile {
                v: 1,
                sub,
                role: "peer".to_owned(),
                peer_static_private: *key.private(),
                peers: Vec::new(),
            });
            if file.sub != sub {
                return Err(io::Error::other(
                    "Clear local pairings before switching the signed-in Murage account",
                ));
            }
            if file.peer_static_private != *key.private() {
                return Err(io::Error::other(
                    "Another pairing changed this machine's key; start again",
                ));
            }
            if file
                .peers
                .iter()
                .any(|other| other.peer_pairing_counter > row.peer_pairing_counter)
            {
                return Err(io::Error::other("Remote machine counter changed"));
            }
            // Dead rows (an older counter left by a crash between mark and prune, or no valid confirmation) pair
            // nothing and block nothing (REVIEW-1 note 3).
            let mut peers = std::mem::take(&mut file.peers);
            peers.retain(|other| {
                other.peer_pairing_counter == row.peer_pairing_counter
                    && file.confirmed(host, other)
            });
            file.peers = peers;
            if file.peers.iter().any(|other| {
                other.pair_ref == row.pair_ref
                    || (other.machine_id == row.machine_id)
                        != (other.peer_static_public == row.peer_static_public)
            }) {
                return Err(io::Error::other(
                    "Remove the old pairing of this machine before pairing it again",
                ));
            }
            // Re-pairing the same machine and key replaces its row (and its choice); older counters go.
            file.peers
                .retain(|other| other.machine_id != row.machine_id);
            file.confirm(host, &mut row);
            file.peers.push(row);
            Ok(())
        })
    }

    /// The local "deliver without asking" choice for one exact pairing (W-XPEER §2.2), after the terminal's key
    /// confirmation. Refused unless the displayed pin, subject and counter still match; true only after a durable save.
    pub fn set_choice(
        &self,
        sub: Uuid,
        shown: &PeerPin,
        counters: &PeerCounters,
        host: &super::keys::StaticKey,
        deliver_without_asking: bool,
    ) -> io::Result<()> {
        self.edit(|file| {
            let saved = self.read_marks()?.get(&sub).copied().unwrap_or(0);
            let changed = || io::Error::other("This pairing changed; open Machines again");
            let file = file
                .as_mut()
                .filter(|file| file.sub == sub)
                .ok_or_else(changed)?;
            let at = file
                .peers
                .iter()
                .position(|row| {
                    row.pair_ref == shown.pair_ref
                        && row.machine_id == shown.machine_id
                        && row.peer_static_public == shown.peer_static_public
                        && row.peer_pairing_counter == shown.counter
                        && row.peer_pairing_counter >= saved
                        && counters.is_current(sub, row.peer_pairing_counter)
                        && file.confirmed(host, row)
                })
                .ok_or_else(changed)?;
            let mut row = file.peers[at].clone();
            row.deliver_without_asking = deliver_without_asking;
            file.confirm(host, &mut row);
            file.peers[at] = row;
            Ok(())
        })
    }

    /// Record authenticated contact. Rereads under the lock, so a choice saved meanwhile is kept.
    pub fn touch(&self, pair_ref: [u8; 16], now: u64) -> io::Result<()> {
        self.edit(|file| {
            if let Some(row) = file
                .as_mut()
                .and_then(|file| file.peers.iter_mut().find(|row| row.pair_ref == pair_ref))
            {
                row.last_seen_unix = row.last_seen_unix.max(now);
            }
            Ok(())
        })
    }

    /// `/remote revoke --peer <ref>`: remove one pairing and its choice, even offline.
    pub fn revoke(&self, pair_ref: [u8; 16]) -> io::Result<()> {
        self.edit(|file| {
            if let Some(file) = file.as_mut() {
                file.peers.retain(|row| row.pair_ref != pair_ref);
            }
            Ok(())
        })
    }

    /// `/remote revoke --peer all` (Unpair all machines): remove every machine pairing; the local key stays for the
    /// next ceremony. A damaged file is removed unread (R-444 (2)).
    pub fn revoke_all(&self) -> io::Result<()> {
        if self.damaged() {
            return self.clear_subject();
        }
        self.edit(|file| {
            if let Some(file) = file.as_mut() {
                file.peers.clear();
            }
            Ok(())
        })
    }

    /// Clearing the subject retires the local peer key with every row (W-XPEER §6). Removes the file unread, so a
    /// damaged one goes too (R-444 (2)).
    pub fn clear_subject(&self) -> io::Result<()> {
        self.check_writable()?;
        let _lock = store::lock(&self.root, LOCK)?;
        store::remove(&self.root, PEERS)?;
        store::sync_directory(&self.root)
    }

    pub fn prune(&self, now: u64, ttl_days: u32) -> io::Result<()> {
        let ttl = u64::from(ttl_days) * 86_400;
        self.edit(|file| {
            if let Some(file) = file.as_mut() {
                file.peers
                    .retain(|row| now.saturating_sub(row.last_seen_unix) < ttl);
            }
            Ok(())
        })
    }

    /// Observe the relay's peer counter for `sub` (W-XPEER §2.4). Acknowledge only on `Current` or `Increased`; an
    /// increase is saved as the peer mark before anything else, then older rows are pruned.
    pub fn observe_counter(
        &mut self,
        counters: &mut PeerCounters,
        sub: Uuid,
        value: u64,
    ) -> CounterObservation {
        let observed = counters.0.observe(sub, value);
        let retry = observed == CounterObservation::Current && counters.0.unsaved.contains(&sub);
        if observed != CounterObservation::Increased && !retry {
            return observed;
        }
        match self.save_mark(sub, value) {
            Ok(()) => {
                counters.0.unsaved.remove(&sub);
                CounterObservation::Increased
            }
            Err(_) => {
                tracing::warn!(
                    "Remote machine mark could not be saved; the unpair is not acknowledged"
                );
                counters.0.unsaved.insert(sub);
                CounterObservation::Unsaved
            }
        }
    }

    fn save_mark(&self, sub: Uuid, value: u64) -> io::Result<()> {
        self.check_writable()?;
        let mark = {
            let _lock = store::lock(&self.root, LOCK)?;
            save_marks_file(&self.root, PEER_MARKS, sub, value)?
        };
        // A damaged file pairs nothing and is removed unread later; it never holds back the acknowledgement.
        if self.damaged() {
            return Ok(());
        }
        self.edit(|file| {
            if let Some(file) = file.as_mut().filter(|file| file.sub == sub) {
                file.peers.retain(|row| row.peer_pairing_counter >= mark);
            }
            Ok(())
        })
    }
}

fn read_peer_file(root: &Path) -> io::Result<Option<PeerFile>> {
    let mut file = match store::read_file(root, PEERS) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut file, &mut bytes)?;
    let parsed = PeerFile::parse(&bytes);
    bytes.iter_mut().for_each(|byte| *byte = 0);
    parsed.map(Some)
}

fn read_marks_file(root: &Path, name: &str) -> io::Result<HashMap<Uuid, u64>> {
    let marks: BTreeMap<Uuid, String> = match store::read_file(root, name) {
        Ok(file) => serde_json::from_reader(io::BufReader::new(file))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    marks
        .into_iter()
        .map(|(sub, mark)| match mark.parse::<u64>() {
            Ok(value) if value.to_string() == mark => Ok((sub, value)),
            _ => Err(io::Error::other("noncanonical pairing mark")),
        })
        .collect()
}

/// Raise the saved mark of `sub` to `value` and return it; the caller holds the store lock.
fn save_marks_file(root: &Path, name: &str, sub: Uuid, value: u64) -> io::Result<u64> {
    let mut marks = read_marks_file(root, name)?;
    let mark = marks.entry(sub).or_default();
    *mark = (*mark).max(value);
    let mark = *mark;
    let encoded: BTreeMap<Uuid, String> = marks
        .into_iter()
        .map(|(sub, mark)| (sub, mark.to_string()))
        .collect();
    store::replace(root, name, |file| {
        Ok(serde_json::to_writer(file, &encoded)?)
    })?;
    Ok(mark)
}

fn check_root_writable(root: &Path) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::Error::other(
            "Remote pairing requires an absolute FUIGO_HOME",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        // A missing store on the ordinary path can be created through the parent.
        let path = if root.exists() {
            root
        } else {
            root.parent().unwrap_or(root)
        };
        if fuigo_sandbox::path_is_effectively_readonly(path).map_err(io::Error::other)? {
            return Err(io::Error::other(READ_ONLY_MESSAGE));
        }
    }
    Ok(())
}

/// B[n] in JSON: canonical unpadded base64url (WIRE Encoding).
mod b64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer, const N: usize>(
        value: &[u8; N],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        deserializer: D,
    ) -> Result<[u8; N], D::Error> {
        let mut text = String::deserialize(deserializer)?;
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&text);
        zeroize::Zeroize::zeroize(&mut text);
        let mut bytes = decoded.map_err(|_| serde::de::Error::custom("invalid bytes"))?;
        let fixed = <[u8; N]>::try_from(bytes.as_slice())
            .map_err(|_| serde::de::Error::custom("invalid length"));
        zeroize::Zeroize::zeroize(&mut bytes);
        fixed
    }
}

mod decimal_counter {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        let value: u64 = text.parse().map_err(serde::de::Error::custom)?;
        if text != value.to_string() {
            return Err(serde::de::Error::custom("noncanonical pairing counter"));
        }
        Ok(value)
    }
}

#[cfg(test)]
#[path = "tests/devices.rs"]
mod tests;
