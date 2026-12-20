use std::io::{self, Read, Write};
use std::path::Path;

use curve25519_dalek::montgomery::MontgomeryPoint;
use rand::TryRngCore as _;
use sha2::{Digest, Sha256};
use zeroize::Zeroize as _;

use super::{devices, store};

const HOST_KEY: &str = "host_key";

pub struct StaticKey([u8; 32]);

impl StaticKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn public(&self) -> [u8; 32] {
        MontgomeryPoint::mul_base_clamped(self.0).to_bytes()
    }

    pub(super) fn private(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn read(fuigo_home: &Path) -> io::Result<Self> {
        let root = fuigo_home.join(fuigo_config::REMOTE_PAIRING_DIR);
        let mut file = store::read_file(&root, HOST_KEY)?;
        let mut key = Self([0; 32]);
        file.read_exact(&mut key.0)?;
        if file.read(&mut [0])? != 0 {
            return Err(io::Error::other("Invalid Remote host key length"));
        }
        Ok(key)
    }

    /// The interactive pager calls this only after checking that local devices can be changed.
    pub fn load_or_create(fuigo_home: &Path) -> io::Result<Self> {
        match Self::read(fuigo_home) {
            Ok(key) => return Ok(key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let store = devices::DeviceStore::new(fuigo_home);
        store.check_writable()?;
        let _lock = store::lock(&store.root, devices::LOCK)?;
        match Self::read(fuigo_home) {
            Ok(key) => Ok(key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let key = Self(random()?);
                store::replace(&store.root, HOST_KEY, |file| file.write_all(&key.0))?;
                Ok(key)
            }
            Err(error) => Err(error),
        }
    }
}

impl Drop for StaticKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// This machine's peer static key (W-XPEER §2.2 step 2): only the peer role, a type of its own so it can never be handed
/// to a phone handshake, pairing or verb. Kept in `peers.json`, never in `host_key`.
pub struct PeerKey([u8; 32]);

impl PeerKey {
    /// A new key, held in memory until the first confirmed pairing saves it.
    pub fn generate() -> io::Result<Self> {
        Ok(Self(random()?))
    }

    pub(super) fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn public(&self) -> [u8; 32] {
        MontgomeryPoint::mul_base_clamped(self.0).to_bytes()
    }

    pub(super) fn private(&self) -> &[u8; 32] {
        &self.0
    }
}

impl Drop for PeerKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for PeerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PeerKey(..)")
    }
}

pub(super) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(io::Error::other)?;
    Ok(bytes)
}

pub fn key_id(public: &[u8; 32]) -> [u8; 16] {
    let hash = Sha256::digest(public);
    std::array::from_fn(|i| hash[i])
}

pub fn session_hash(session_id: uuid::Uuid) -> [u8; 32] {
    Sha256::digest(
        session_id
            .hyphenated()
            .encode_lower(&mut uuid::Uuid::encode_buffer())
            .as_bytes(),
    )
    .into()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "mutations are limited to the test's temporary host key store"
)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_pagers_get_the_same_host_key() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path();
        let (one, two) = std::thread::scope(|scope| {
            let one = scope.spawn(|| StaticKey::load_or_create(path).unwrap().public());
            let two = scope.spawn(|| StaticKey::load_or_create(path).unwrap().public());
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(one == two && one == StaticKey::read(path).unwrap().public());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let key = path.join(fuigo_config::REMOTE_PAIRING_DIR).join(HOST_KEY);
            assert_eq!(key.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            let renamed = key.with_extension("old");
            std::fs::rename(&key, &renamed).unwrap();
            std::os::unix::fs::symlink(renamed, &key).unwrap();
            assert!(StaticKey::load_or_create(path).is_err());
        }
    }
}
