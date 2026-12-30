//! Wire format of `core.files` stream records: one type byte, then fixed big-endian fields.
//! Everything travels inside the authenticated, encrypted session; this layer only has to
//! be unambiguous and bounded.

use anybridge_core::wire::MAX_STREAM_PAYLOAD;

pub const T_OFFER: u8 = 0x01;
pub const T_ACCEPT: u8 = 0x02;
pub const T_REJECT: u8 = 0x03;
pub const T_DATA: u8 = 0x04;
pub const T_ACK: u8 = 0x05;
pub const T_DONE: u8 = 0x06;
pub const T_COMPLETE: u8 = 0x07;
pub const T_FAILED: u8 = 0x08;
/// Sender gave up on its transfer `id`.
pub const T_CANCEL_SENDER: u8 = 0x09;
/// Receiver gave up on the sender's transfer `id`.
pub const T_CANCEL_RECEIVER: u8 = 0x0a;

/// type + id + offset
pub const DATA_HEADER: usize = 1 + 8 + 8;
/// File bytes per data record.
pub const CHUNK: usize = MAX_STREAM_PAYLOAD - DATA_HEADER;
pub const MAX_NAME: usize = 1024;
pub const MAX_REASON: usize = 512;

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// Sender → receiver: "I want to send this file". Re-sent with the same id after a
    /// reconnect; the receiver answers with how much it already has.
    Offer { id: u64, size: u64, name: String },
    /// Receiver → sender: "send from `offset`". Also used mid-transfer to ask for a resend
    /// after a gap.
    Accept { id: u64, offset: u64 },
    Reject { id: u64, reason: String },
    /// Data is decoded lazily from the record buffer (see [`data_parts`]).
    Data { id: u64, offset: u64 },
    /// Receiver → sender: everything below `offset` is written to disk.
    Ack { id: u64, offset: u64 },
    /// Sender → receiver: all data sent; SHA-256 of the whole file.
    Done { id: u64, sha256: [u8; 32] },
    /// Receiver → sender: verified and saved.
    Complete { id: u64 },
    /// Receiver → sender: could not save (checksum mismatch, disk error, …).
    Failed { id: u64, reason: String },
    CancelBySender { id: u64, reason: String },
    CancelByReceiver { id: u64, reason: String },
}

fn put_str(out: &mut Vec<u8>, s: &str, max: usize) {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    out.extend_from_slice(&(end as u16).to_be_bytes());
    out.extend_from_slice(&s.as_bytes()[..end]);
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u64(&mut self) -> Option<u64> {
        let (a, b) = self.0.split_at_checked(8)?;
        self.0 = b;
        Some(u64::from_be_bytes(a.try_into().ok()?))
    }
    fn bytes32(&mut self) -> Option<[u8; 32]> {
        let (a, b) = self.0.split_at_checked(32)?;
        self.0 = b;
        a.try_into().ok()
    }
    fn str(&mut self, max: usize) -> Option<String> {
        let (l, rest) = self.0.split_at_checked(2)?;
        let len = u16::from_be_bytes([l[0], l[1]]) as usize;
        if len > max {
            return None;
        }
        let (s, rest) = rest.split_at_checked(len)?;
        self.0 = rest;
        String::from_utf8(s.to_vec()).ok()
    }
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(64);
        let id_off = |o: &mut Vec<u8>, t: u8, id: u64, off: u64| {
            o.push(t);
            o.extend_from_slice(&id.to_be_bytes());
            o.extend_from_slice(&off.to_be_bytes());
        };
        let id_reason = |o: &mut Vec<u8>, t: u8, id: u64, r: &str| {
            o.push(t);
            o.extend_from_slice(&id.to_be_bytes());
            put_str(o, r, MAX_REASON);
        };
        match self {
            Msg::Offer { id, size, name } => {
                id_off(&mut o, T_OFFER, *id, *size);
                put_str(&mut o, name, MAX_NAME);
            }
            Msg::Accept { id, offset } => id_off(&mut o, T_ACCEPT, *id, *offset),
            Msg::Reject { id, reason } => id_reason(&mut o, T_REJECT, *id, reason),
            Msg::Data { id, offset } => id_off(&mut o, T_DATA, *id, *offset),
            Msg::Ack { id, offset } => id_off(&mut o, T_ACK, *id, *offset),
            Msg::Done { id, sha256 } => {
                o.push(T_DONE);
                o.extend_from_slice(&id.to_be_bytes());
                o.extend_from_slice(sha256);
            }
            Msg::Complete { id } => {
                o.push(T_COMPLETE);
                o.extend_from_slice(&id.to_be_bytes());
            }
            Msg::Failed { id, reason } => id_reason(&mut o, T_FAILED, *id, reason),
            Msg::CancelBySender { id, reason } => id_reason(&mut o, T_CANCEL_SENDER, *id, reason),
            Msg::CancelByReceiver { id, reason } => id_reason(&mut o, T_CANCEL_RECEIVER, *id, reason),
        }
        o
    }

    /// Decode a record. For `Data`, the payload stays in the buffer: use [`data_parts`].
    pub fn decode(b: &[u8]) -> Option<Msg> {
        let (&t, rest) = b.split_first()?;
        let mut r = Reader(rest);
        Some(match t {
            T_OFFER => Msg::Offer { id: r.u64()?, size: r.u64()?, name: r.str(MAX_NAME)? },
            T_ACCEPT => Msg::Accept { id: r.u64()?, offset: r.u64()? },
            T_REJECT => Msg::Reject { id: r.u64()?, reason: r.str(MAX_REASON)? },
            T_DATA => Msg::Data { id: r.u64()?, offset: r.u64()? },
            T_ACK => Msg::Ack { id: r.u64()?, offset: r.u64()? },
            T_DONE => Msg::Done { id: r.u64()?, sha256: r.bytes32()? },
            T_COMPLETE => Msg::Complete { id: r.u64()? },
            T_FAILED => Msg::Failed { id: r.u64()?, reason: r.str(MAX_REASON)? },
            T_CANCEL_SENDER => Msg::CancelBySender { id: r.u64()?, reason: r.str(MAX_REASON)? },
            T_CANCEL_RECEIVER => Msg::CancelByReceiver { id: r.u64()?, reason: r.str(MAX_REASON)? },
            _ => return None,
        })
    }
}

/// A data record with room for `len` bytes of file data after the header.
pub fn data_record(id: u64, offset: u64, len: usize) -> Vec<u8> {
    let mut o = Vec::with_capacity(DATA_HEADER + len);
    o.push(T_DATA);
    o.extend_from_slice(&id.to_be_bytes());
    o.extend_from_slice(&offset.to_be_bytes());
    o
}

/// The file bytes of a data record.
pub fn data_payload(rec: &[u8]) -> &[u8] {
    &rec[DATA_HEADER.min(rec.len())..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let msgs = [
            Msg::Offer { id: 7, size: 1 << 40, name: "ünïcode file.txt".into() },
            Msg::Accept { id: 1, offset: 99 },
            Msg::Reject { id: 2, reason: "no space".into() },
            Msg::Ack { id: 3, offset: 4 },
            Msg::Done { id: 5, sha256: [9; 32] },
            Msg::Complete { id: 6 },
            Msg::Failed { id: 8, reason: "x".into() },
            Msg::CancelBySender { id: 10, reason: String::new() },
            Msg::CancelByReceiver { id: 11, reason: "y".into() },
        ];
        for m in msgs {
            assert_eq!(Msg::decode(&m.encode()), Some(m));
        }
        let mut d = data_record(4, 1000, 3);
        d.extend_from_slice(b"abc");
        assert_eq!(Msg::decode(&d), Some(Msg::Data { id: 4, offset: 1000 }));
        assert_eq!(data_payload(&d), b"abc");
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(Msg::decode(&[]), None);
        assert_eq!(Msg::decode(&[T_OFFER, 1, 2]), None);
        assert_eq!(Msg::decode(&[0xff; 40]), None);
        // name length beyond the buffer
        let mut o = vec![T_OFFER];
        o.extend_from_slice(&[0; 16]);
        o.extend_from_slice(&500u16.to_be_bytes());
        assert_eq!(Msg::decode(&o), None);
    }

    // Checked at compile time: a data record always fits one stream record.
    const _: () = assert!(DATA_HEADER + CHUNK <= MAX_STREAM_PAYLOAD && CHUNK > 60_000);
}
