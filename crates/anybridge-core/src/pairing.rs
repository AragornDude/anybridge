//! Pairing offers and the `anybridge://pair` URI carried in the QR code.
//!
//! `anybridge://pair?v=1&pk=<b64url static key>&t=<b64url 32-byte token>&a=<addr>,<addr>`
//!
//! The QR code is the trust anchor: the scanner authenticates the displaying device by its
//! full static key, and the one-time token (used as the Noise PSK) proves to the displaying
//! device that the connecting party actually saw the code. Offers expire after 120 s and are
//! consumed on first success.

use crate::error::{Error, Result};
use crate::identity::KEY_LEN;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
pub const URI_PREFIX: &str = "anybridge://pair?";
const MAX_ADDRS: usize = 8;

pub struct PairingOffer {
    pub id: u64,
    pub token: Zeroizing<[u8; 32]>,
    pub expires: Instant,
}

impl PairingOffer {
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.expires
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingUri {
    pub public_key: [u8; KEY_LEN],
    pub token: [u8; 32],
    pub addrs: Vec<SocketAddr>,
}

impl PairingUri {
    pub fn encode(&self) -> String {
        let addrs: Vec<String> = self.addrs.iter().take(MAX_ADDRS).map(|a| a.to_string()).collect();
        format!(
            "{URI_PREFIX}v=1&pk={}&t={}&a={}",
            B64URL.encode(self.public_key),
            B64URL.encode(self.token),
            addrs.join(",")
        )
    }

    pub fn parse(uri: &str) -> Result<Self> {
        let q = uri
            .trim()
            .strip_prefix(URI_PREFIX)
            .ok_or_else(|| Error::Invalid("not an anybridge pairing link".into()))?;
        let (mut v, mut pk, mut t, mut a) = (None, None, None, None);
        for kv in q.split('&') {
            let Some((k, val)) = kv.split_once('=') else { continue };
            match k {
                "v" => v = Some(val),
                "pk" => pk = Some(val),
                "t" => t = Some(val),
                "a" => a = Some(val),
                _ => {} // forward compatible
            }
        }
        if v != Some("1") {
            return Err(Error::Invalid("unsupported pairing link version".into()));
        }
        let dec32 = |s: Option<&str>, what: &str| -> Result<[u8; 32]> {
            s.and_then(|s| B64URL.decode(s).ok())
                .and_then(|v| v.try_into().ok())
                .ok_or_else(|| Error::Invalid(format!("pairing link has a bad {what}")))
        };
        let public_key = dec32(pk, "public key")?;
        let token = dec32(t, "token")?;
        let addrs: Vec<SocketAddr> = a
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .take(MAX_ADDRS)
            .filter_map(|s| s.parse().ok())
            .collect();
        if addrs.is_empty() {
            return Err(Error::Invalid("pairing link contains no usable address".into()));
        }
        Ok(PairingUri { public_key, token, addrs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let u = PairingUri {
            public_key: [3; 32],
            token: [4; 32],
            addrs: vec!["192.168.1.2:41717".parse().unwrap(), "[fd7a:115c:a1e0::5]:41717".parse().unwrap()],
        };
        assert_eq!(PairingUri::parse(&u.encode()).unwrap(), u);
        assert!(PairingUri::parse("https://evil").is_err());
        assert!(PairingUri::parse("anybridge://pair?v=2&pk=x").is_err());
    }
}
