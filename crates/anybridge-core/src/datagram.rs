//! Encrypted, unordered, lossy datagrams for real-time data (audio).
//!
//! Over IP sessions these travel as UDP packets; over Bluetooth they ride the session stream
//! as `REC_DATAGRAM` records (dropped rather than queued when the link is congested).
//!
//! Keys are never derived from anything sent in the clear: when a session becomes ready,
//! each side generates a random receive key and connection id and sends them to the peer
//! *inside the authenticated, encrypted Noise session* (`DatagramOffer`). The peer seals
//! datagrams to us with that key. A key lives as long as its session.
//!
//! UDP packet: `conn_id (8) || counter (8, BE) || ChaCha20-Poly1305(key, nonce = 0^4 || counter,
//! aad = conn_id || counter, plaintext = channel (1) || payload)`.
//! Receivers keep a 128-packet sliding replay window per key.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};

pub const CONN_ID_LEN: usize = 8;
const HEADER_LEN: usize = CONN_ID_LEN + 8;
const TAG_LEN: usize = 16;
/// Keep UDP datagrams below a typical path MTU (1280 for IPv6 minus headers).
pub const MAX_DATAGRAM_PAYLOAD: usize = 1100;

/// Plugin datagram channels (first plaintext byte).
pub const CHANNEL_AUDIO: u8 = 1;

pub struct SealKey {
    conn_id: [u8; CONN_ID_LEN],
    cipher: ChaCha20Poly1305,
    counter: u64,
}

impl SealKey {
    pub fn new(conn_id: [u8; CONN_ID_LEN], key: &[u8; 32]) -> Self {
        SealKey { conn_id, cipher: ChaCha20Poly1305::new_from_slice(key).expect("32-byte key"), counter: 0 }
    }

    pub fn seal(&mut self, channel: u8, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() > MAX_DATAGRAM_PAYLOAD {
            return None;
        }
        let counter = self.counter;
        self.counter = self.counter.checked_add(1)?;
        let mut header = [0u8; HEADER_LEN];
        header[..CONN_ID_LEN].copy_from_slice(&self.conn_id);
        header[CONN_ID_LEN..].copy_from_slice(&counter.to_be_bytes());
        let mut plain = Vec::with_capacity(1 + payload.len());
        plain.push(channel);
        plain.extend_from_slice(payload);
        let ct = self.cipher.encrypt(&nonce(counter), Payload { msg: &plain, aad: &header }).ok()?;
        let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&ct);
        Some(out)
    }
}

pub struct OpenKey {
    cipher: ChaCha20Poly1305,
    window: ReplayWindow,
}

impl OpenKey {
    pub fn new(key: &[u8; 32]) -> Self {
        OpenKey { cipher: ChaCha20Poly1305::new_from_slice(key).expect("32-byte key"), window: ReplayWindow::default() }
    }

    /// Authenticate, decrypt and replay-check. Returns (channel, payload).
    pub fn open(&mut self, packet: &[u8]) -> Option<(u8, Vec<u8>)> {
        if packet.len() < HEADER_LEN + TAG_LEN + 1 {
            return None;
        }
        let (header, ct) = packet.split_at(HEADER_LEN);
        let counter = u64::from_be_bytes(header[CONN_ID_LEN..].try_into().ok()?);
        if !self.window.may_accept(counter) {
            return None;
        }
        let plain = self.cipher.decrypt(&nonce(counter), Payload { msg: ct, aad: header }).ok()?;
        // Only mark as seen once authenticated, so forged packets can't poison the window.
        if !self.window.accept(counter) {
            return None;
        }
        let (&channel, payload) = plain.split_first()?;
        Some((channel, payload.to_vec()))
    }
}

/// Connection id of a UDP packet (to find its key).
pub fn conn_id(packet: &[u8]) -> Option<[u8; CONN_ID_LEN]> {
    packet.get(..CONN_ID_LEN)?.try_into().ok()
}

fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::from(n)
}

/// Sliding window of the last 128 counters.
#[derive(Default)]
struct ReplayWindow {
    /// Highest counter accepted + 1 (0 = nothing yet).
    top: u64,
    bits: u128,
}

impl ReplayWindow {
    fn may_accept(&self, n: u64) -> bool {
        if self.top == 0 || n >= self.top {
            return true;
        }
        let age = self.top - 1 - n;
        age < 128 && self.bits & (1u128 << age) == 0
    }

    fn accept(&mut self, n: u64) -> bool {
        if !self.may_accept(n) {
            return false;
        }
        if self.top == 0 || n >= self.top {
            let shift = if self.top == 0 { 128 } else { n + 1 - self.top };
            self.bits = if shift >= 128 { 0 } else { self.bits << shift };
            self.bits |= 1;
            self.top = n + 1;
        } else {
            self.bits |= 1u128 << (self.top - 1 - n);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip_and_replay() {
        let key = [5u8; 32];
        let mut tx = SealKey::new([1; 8], &key);
        let mut rx = OpenKey::new(&key);
        let p1 = tx.seal(CHANNEL_AUDIO, b"frame one").unwrap();
        let p2 = tx.seal(CHANNEL_AUDIO, b"frame two").unwrap();
        assert_eq!(conn_id(&p1), Some([1; 8]));
        // Out of order is fine, replays are not.
        assert_eq!(rx.open(&p2).unwrap(), (CHANNEL_AUDIO, b"frame two".to_vec()));
        assert_eq!(rx.open(&p1).unwrap(), (CHANNEL_AUDIO, b"frame one".to_vec()));
        assert!(rx.open(&p1).is_none());
        assert!(rx.open(&p2).is_none());
    }

    #[test]
    fn tampering_and_wrong_key_rejected() {
        let mut tx = SealKey::new([1; 8], &[5u8; 32]);
        let mut p = tx.seal(1, b"hello").unwrap();
        assert!(OpenKey::new(&[6u8; 32]).open(&p).is_none());
        let last = p.len() - 1;
        p[last] ^= 1;
        assert!(OpenKey::new(&[5u8; 32]).open(&p).is_none());
        // A forged packet with a huge counter must not shift the window.
        let mut rx = OpenKey::new(&[5u8; 32]);
        let mut forged = tx.seal(1, b"x").unwrap();
        forged[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(rx.open(&forged).is_none());
        assert!(rx.open(&tx.seal(1, b"y").unwrap()).is_some());
    }

    #[test]
    fn window_drops_ancient_packets() {
        let key = [9u8; 32];
        let mut tx = SealKey::new([2; 8], &key);
        let mut rx = OpenKey::new(&key);
        let old = tx.seal(1, b"old").unwrap();
        let mut last = None;
        for _ in 0..200 {
            last = Some(tx.seal(1, b"new").unwrap());
        }
        assert!(rx.open(&last.unwrap()).is_some());
        assert!(rx.open(&old).is_none(), "older than the 128-packet window");
        assert!(tx.seal(1, &vec![0; MAX_DATAGRAM_PAYLOAD + 1]).is_none());
    }
}
