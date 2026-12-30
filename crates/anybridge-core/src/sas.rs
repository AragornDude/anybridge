//! "Nearby" pairing: discovery beacons and short-authentication-string (SAS) helpers.
//!
//! Flow (both devices have the pairing menu open):
//!  1. Each device broadcasts a pairing beacon (name, port, random offer id) for 120 s and
//!     lists the beacons it hears.
//!  2. The user picks a device; we connect and run `Noise_XX` (neither side knows the
//!     other's key yet).
//!  3. Commit/reveal: initiator sends `H(h || nonce_i)`, responder replies with `nonce_r`,
//!     initiator reveals `nonce_i`. The 6-digit code is `H(h || nonce_i || nonce_r)`. Because
//!     each side commits to its randomness before seeing the other's, a man-in-the-middle
//!     cannot search for colliding codes: it gets one blind guess (1 in 10^6).
//!  4. Both users compare the codes and confirm; only then are pairing records exchanged.
//!
//! Security relies on users actually comparing the codes, which is why QR pairing (which
//! verifies the full key automatically) remains the recommended method.

use sha2::{Digest, Sha256};
use std::time::Duration;

pub const PAIR_BEACON_MAGIC: &[u8; 4] = b"ABP1";
pub const PAIR_BEACON_VERSION: u8 = 1;
pub const NEARBY_WINDOW: Duration = Duration::from_secs(120);
pub const NEARBY_BEACON_INTERVAL: Duration = Duration::from_secs(1);
/// A nearby device disappears from the list this long after its last beacon.
pub const NEARBY_STALE: Duration = Duration::from_secs(5);
/// How long each user has to confirm the code.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(90);
/// Close the window after this many failed or rejected attempts.
pub const MAX_FAILED_ATTEMPTS: u32 = 3;
const MAX_NAME_BYTES: usize = 64;

pub fn commitment(handshake_hash: &[u8], nonce: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"anybridge-sas-commit/1");
    h.update(handshake_hash);
    h.update(nonce);
    h.finalize().into()
}

/// Six decimal digits, formatted "123 456".
pub fn code(handshake_hash: &[u8], nonce_i: &[u8; 32], nonce_r: &[u8; 32]) -> String {
    let mut h = Sha256::new();
    h.update(b"anybridge-sas-code/1");
    h.update(handshake_hash);
    h.update(nonce_i);
    h.update(nonce_r);
    let d = h.finalize();
    let v = u64::from_be_bytes(d[..8].try_into().expect("8 bytes")) % 1_000_000;
    format!("{:03} {:03}", v / 1000, v % 1000)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairBeacon {
    pub offer_id: [u8; 8],
    pub port: u16,
    pub name: String,
}

impl PairBeacon {
    /// "ABP1" || version || port (u16 BE) || offer id (8) || name length (1) || name (UTF-8)
    pub fn encode(&self) -> Vec<u8> {
        let mut name = self.name.as_bytes();
        if name.len() > MAX_NAME_BYTES {
            let mut end = MAX_NAME_BYTES;
            while !self.name.is_char_boundary(end) {
                end -= 1;
            }
            name = &name[..end];
        }
        let mut p = Vec::with_capacity(16 + name.len());
        p.extend_from_slice(PAIR_BEACON_MAGIC);
        p.push(PAIR_BEACON_VERSION);
        p.extend_from_slice(&self.port.to_be_bytes());
        p.extend_from_slice(&self.offer_id);
        p.push(name.len() as u8);
        p.extend_from_slice(name);
        p
    }

    pub fn decode(p: &[u8]) -> Option<Self> {
        if p.len() < 16 || &p[..4] != PAIR_BEACON_MAGIC || p[4] != PAIR_BEACON_VERSION {
            return None;
        }
        let port = u16::from_be_bytes([p[5], p[6]]);
        let offer_id: [u8; 8] = p[7..15].try_into().ok()?;
        let len = p[15] as usize;
        if port == 0 || len > MAX_NAME_BYTES || p.len() != 16 + len {
            return None;
        }
        let name = String::from_utf8_lossy(&p[16..]).into_owned();
        Some(PairBeacon { offer_id, port, name })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_roundtrip_and_truncation() {
        let b = PairBeacon { offer_id: [1; 8], port: 41717, name: "Pixel 8a".into() };
        assert_eq!(PairBeacon::decode(&b.encode()), Some(b));
        let long = PairBeacon { offer_id: [2; 8], port: 1, name: "é".repeat(100) };
        let d = PairBeacon::decode(&long.encode()).unwrap();
        assert!(d.name.len() <= MAX_NAME_BYTES);
        assert!(PairBeacon::decode(b"ABP1").is_none());
    }

    #[test]
    fn code_depends_on_everything() {
        let h = [7u8; 32];
        let c = code(&h, &[1; 32], &[2; 32]);
        assert_eq!(c.len(), 7);
        assert_ne!(c, code(&h, &[1; 32], &[3; 32]));
        assert_ne!(c, code(&[8u8; 32], &[1; 32], &[2; 32]));
        assert_ne!(commitment(&h, &[1; 32]), commitment(&h, &[2; 32]));
    }
}
