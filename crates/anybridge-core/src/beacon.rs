//! LAN presence beacons.
//!
//! Packet (15 bytes): "ABB1" || version (1) || hint (8) || tcp port (u16 BE).
//! `hint = HMAC-SHA256(beacon_key, "anybridge-beacon" || bucket)[..8]`, bucket = unix_time / 300.
//! The beacon key is a per-device secret shared only with paired peers, so to anyone else the
//! hint is a random value that changes every five minutes and cannot be linked to the device.
//! Beacons are unauthenticated hints only: they trigger an IK dial, never trust.

use hmac::{KeyInit, Mac};
use std::time::{SystemTime, UNIX_EPOCH};

pub const BEACON_MAGIC: &[u8; 4] = b"ABB1";
pub const BEACON_VERSION: u8 = 1;
pub const BEACON_LEN: usize = 15;
pub const BUCKET_SECS: u64 = 300;

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

pub fn current_bucket() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) / BUCKET_SECS
}

pub fn hint(beacon_key: &[u8; 32], bucket: u64) -> [u8; 8] {
    let mut mac = HmacSha256::new_from_slice(beacon_key).expect("hmac accepts any key length");
    mac.update(b"anybridge-beacon");
    mac.update(&bucket.to_be_bytes());
    let out = mac.finalize().into_bytes();
    let mut h = [0u8; 8];
    h.copy_from_slice(&out[..8]);
    h
}

pub fn encode(beacon_key: &[u8; 32], port: u16) -> [u8; BEACON_LEN] {
    let mut p = [0u8; BEACON_LEN];
    p[..4].copy_from_slice(BEACON_MAGIC);
    p[4] = BEACON_VERSION;
    p[5..13].copy_from_slice(&hint(beacon_key, current_bucket()));
    p[13..15].copy_from_slice(&port.to_be_bytes());
    p
}

/// Returns (hint, port) for a well-formed beacon.
pub fn decode(p: &[u8]) -> Option<([u8; 8], u16)> {
    if p.len() != BEACON_LEN || &p[..4] != BEACON_MAGIC || p[4] != BEACON_VERSION {
        return None;
    }
    let mut h = [0u8; 8];
    h.copy_from_slice(&p[5..13]);
    let port = u16::from_be_bytes([p[13], p[14]]);
    if port == 0 {
        return None;
    }
    Some((h, port))
}

/// Does `h` match `beacon_key` in the current bucket or an adjacent one (clock skew)?
pub fn matches(beacon_key: &[u8; 32], h: &[u8; 8]) -> bool {
    let b = current_bucket();
    [b.saturating_sub(1), b, b + 1].iter().any(|&bk| {
        let exp = hint(beacon_key, bk);
        subtle::ConstantTimeEq::ct_eq(&exp[..], &h[..]).into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let k = [9u8; 32];
        let p = encode(&k, 41717);
        let (h, port) = decode(&p).unwrap();
        assert_eq!(port, 41717);
        assert!(matches(&k, &h));
        assert!(!matches(&[8u8; 32], &h));
        assert_ne!(hint(&k, 1), hint(&k, 2));
    }
}
