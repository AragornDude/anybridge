//! Device identity: a long-term X25519 static key. `DeviceId = SHA-256(public key)`.

use crate::error::{Error, Result};
use crate::storage::SecretStore;
use sha2::{Digest, Sha256};
use std::fmt;
use zeroize::Zeroizing;

pub const NOISE_SESSION: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_PAIRING: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_NEARBY: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
pub const KEY_LEN: usize = 32;

const IDENTITY_SECRET_NAME: &str = "identity.key";
/// Version tag for the identity blob: 1 byte version, 32 bytes private, 32 bytes public.
const IDENTITY_BLOB_V1: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub [u8; 32]);

impl DeviceId {
    pub fn from_public_key(pk: &[u8; KEY_LEN]) -> Self {
        DeviceId(Sha256::digest(pk).into())
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(s: &str) -> Result<Self> {
        let bytes = hex::decode(s.trim()).map_err(|_| Error::Invalid("device id is not hex".into()))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::Invalid("device id must be 32 bytes".into()))?;
        Ok(DeviceId(arr))
    }

    /// Short human-readable form, e.g. for logs and UI. Never use it for authentication.
    pub fn short(&self) -> String {
        hex::encode(&self.0[..4])
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

pub struct Identity {
    private: Zeroizing<[u8; KEY_LEN]>,
    public: [u8; KEY_LEN],
    id: DeviceId,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let kp = snow::Builder::new(NOISE_SESSION.parse()?).generate_keypair()?;
        let private: [u8; KEY_LEN] = kp.private[..]
            .try_into()
            .map_err(|_| Error::protocol("unexpected private key length"))?;
        let public: [u8; KEY_LEN] = kp.public[..]
            .try_into()
            .map_err(|_| Error::protocol("unexpected public key length"))?;
        let mut kp = kp;
        zeroize::Zeroize::zeroize(&mut kp.private);
        Ok(Self::from_parts(private, public))
    }

    fn from_parts(private: [u8; KEY_LEN], public: [u8; KEY_LEN]) -> Self {
        Identity { private: Zeroizing::new(private), id: DeviceId::from_public_key(&public), public }
    }

    pub fn load_or_create(store: &dyn SecretStore) -> Result<Self> {
        if let Some(blob) = store.load(IDENTITY_SECRET_NAME)? {
            if blob.len() != 1 + 2 * KEY_LEN || blob[0] != IDENTITY_BLOB_V1 {
                return Err(Error::Storage("identity key blob is corrupt or of an unknown version".into()));
            }
            let mut private = [0u8; KEY_LEN];
            private.copy_from_slice(&blob[1..1 + KEY_LEN]);
            let mut public = [0u8; KEY_LEN];
            public.copy_from_slice(&blob[1 + KEY_LEN..]);
            let ident = Self::from_parts(private, public);
            zeroize::Zeroize::zeroize(&mut private);
            return Ok(ident);
        }
        let ident = Self::generate()?;
        let mut blob = Zeroizing::new(Vec::with_capacity(1 + 2 * KEY_LEN));
        blob.push(IDENTITY_BLOB_V1);
        blob.extend_from_slice(&ident.private[..]);
        blob.extend_from_slice(&ident.public);
        store.store(IDENTITY_SECRET_NAME, &blob)?;
        Ok(ident)
    }

    pub fn id(&self) -> DeviceId {
        self.id
    }

    pub fn public_key(&self) -> &[u8; KEY_LEN] {
        &self.public
    }

    pub(crate) fn private_key(&self) -> &[u8; KEY_LEN] {
        &self.private
    }
}

/// Load (or create) a 32-byte random secret by name, e.g. the beacon key.
pub fn load_or_create_secret32(store: &dyn SecretStore, name: &str) -> Result<Zeroizing<[u8; 32]>> {
    if let Some(blob) = store.load(name)? {
        let arr: [u8; 32] = blob[..]
            .try_into()
            .map_err(|_| Error::Storage(format!("secret {name} has the wrong length")))?;
        return Ok(Zeroizing::new(arr));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    rand::fill(&mut key[..]);
    store.store(name, &key[..])?;
    Ok(key)
}
