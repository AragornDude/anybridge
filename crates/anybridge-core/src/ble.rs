//! Bluetooth LE advertisement format.
//!
//! Adverts carry one service-data entry under [`SERVICE_UUID`] (AD type 0x21), 9 bytes, so
//! the whole legacy advert (flags + service data) fits in 31 bytes:
//!
//! ```text
//! presence: 0x11 || hint(6) || psm(u16 BE)     hint = HMAC(beacon_key, "anybridge-ble" || bucket)[..6]
//! pairing:  0x12 || offer(6) || psm(u16 BE)    only while the nearby-pairing menu is open;
//!                                              the device name rides in the scan response
//! ```
//!
//! `psm` is the L2CAP CoC channel to connect to (0 = not accepting Bluetooth connections).
//! Like the LAN beacon, the presence hint is keyed with the beacon key that only paired
//! peers know, and rotates every 5 minutes. Adverts are never trusted: they only prompt an
//! authenticated Noise IK dial.

use hmac::{KeyInit, Mac};

/// anybridge's 128-bit BLE service UUID.
pub const SERVICE_UUID: &str = "56f5c3e1-1e91-4ad7-aa2e-b5091626a598";
pub const ADV_LEN: usize = 9;
const KIND_PRESENCE: u8 = 0x11;
const KIND_PAIRING: u8 = 0x12;

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BleAdvert {
    Presence { hint: [u8; 6], psm: u16 },
    Pairing { offer: [u8; 6], psm: u16 },
}

impl BleAdvert {
    pub fn encode(&self) -> Vec<u8> {
        let (kind, id, psm) = match self {
            BleAdvert::Presence { hint, psm } => (KIND_PRESENCE, hint, psm),
            BleAdvert::Pairing { offer, psm } => (KIND_PAIRING, offer, psm),
        };
        let mut v = Vec::with_capacity(ADV_LEN);
        v.push(kind);
        v.extend_from_slice(id);
        v.extend_from_slice(&psm.to_be_bytes());
        v
    }

    pub fn decode(d: &[u8]) -> Option<Self> {
        if d.len() != ADV_LEN {
            return None;
        }
        let id: [u8; 6] = d[1..7].try_into().ok()?;
        let psm = u16::from_be_bytes([d[7], d[8]]);
        match d[0] {
            KIND_PRESENCE => Some(BleAdvert::Presence { hint: id, psm }),
            KIND_PAIRING => Some(BleAdvert::Pairing { offer: id, psm }),
            _ => None,
        }
    }
}

pub fn presence_hint(beacon_key: &[u8; 32], bucket: u64) -> [u8; 6] {
    let mut mac = HmacSha256::new_from_slice(beacon_key).expect("hmac accepts any key length");
    mac.update(b"anybridge-ble");
    mac.update(&bucket.to_be_bytes());
    let out = mac.finalize().into_bytes();
    out[..6].try_into().expect("6 bytes")
}

/// What the host should currently advertise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertSpec {
    pub service_data: Vec<u8>,
    /// Include the device name in the scan response (pairing adverts only, never presence).
    pub local_name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let p = BleAdvert::Presence { hint: [1, 2, 3, 4, 5, 6], psm: 0x0081 };
        assert_eq!(BleAdvert::decode(&p.encode()), Some(p));
        let q = BleAdvert::Pairing { offer: [9; 6], psm: 0 };
        assert_eq!(BleAdvert::decode(&q.encode()), Some(q));
        assert_eq!(BleAdvert::decode(&[0x13; 9]), None);
        assert_ne!(presence_hint(&[1; 32], 5), presence_hint(&[1; 32], 6));
        // Domain-separated from the LAN beacon hint.
        assert_ne!(presence_hint(&[1; 32], 5)[..], crate::beacon::hint(&[1; 32], 5)[..6]);
    }
}
