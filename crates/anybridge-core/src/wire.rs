//! Byte-level framing shared by every transport.
//!
//! Connection layout:
//!   preamble: MAGIC (4 bytes) || mode (1 byte: 1 session, 2 QR pairing, 3 nearby pairing)            -- plaintext, bound into the Noise prologue
//!   frames:   u16 big-endian length || Noise message      -- handshake messages, then transport messages
//!
//! Every decrypted transport message is a *record*: kind (1 byte) || body.

use crate::error::{Error, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: &[u8; 4] = b"ABR1";
pub const MODE_SESSION: u8 = 1;
pub const MODE_PAIRING: u8 = 2;
/// Nearby (SAS) pairing: Noise_XX followed by commit/reveal and user confirmation.
pub const MODE_NEARBY: u8 = 3;

/// Wire protocol major version. Peers with a different major refuse the session cleanly.
pub const PROTOCOL_VERSION: u32 = 1;

pub const MAX_NOISE_MSG: usize = 65535;
pub const NOISE_TAG_LEN: usize = 16;
/// Largest record (kind byte + body) that fits in one Noise transport message.
pub const MAX_RECORD: usize = MAX_NOISE_MSG - NOISE_TAG_LEN;
/// Largest control-message body.
pub const MAX_CONTROL_BODY: usize = MAX_RECORD - 1;

/// Record kinds.
pub const REC_CONTROL: u8 = 0x01;
/// Sender has switched to a new outgoing key (Noise REKEY); receiver must do the same.
pub const REC_REKEY: u8 = 0x02;
/// Lossy datagram (channel || payload) carried on the stream when UDP isn't available
/// (Bluetooth). Dropped by the sender when the link is congested.
pub const REC_DATAGRAM: u8 = 0x03;
/// Ordered, reliable, flow-controlled plugin stream (channel || payload), e.g. file data.
/// Queued behind control messages and datagrams so bulk data never delays them.
pub const REC_STREAM: u8 = 0x10;
// 0x11..=0x1f remain reserved.
/// Largest plugin payload in one stream record (record kind + channel byte overhead).
pub const MAX_STREAM_PAYLOAD: usize = MAX_RECORD - 2;

/// The Noise prologue: binds the protocol name, version and connection mode into the
/// handshake hash so a downgraded or mislabelled connection fails to authenticate.
pub fn prologue(mode: u8) -> Vec<u8> {
    let mut p = b"anybridge/".to_vec();
    p.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    p.push(mode);
    p
}

pub async fn write_preamble<W: AsyncWrite + Unpin>(w: &mut W, mode: u8) -> Result<()> {
    let mut buf = [0u8; 5];
    buf[..4].copy_from_slice(MAGIC);
    buf[4] = mode;
    w.write_all(&buf).await?;
    Ok(())
}

pub async fn read_preamble<R: AsyncRead + Unpin>(r: &mut R) -> Result<u8> {
    let mut buf = [0u8; 5];
    r.read_exact(&mut buf).await?;
    if &buf[..4] != MAGIC {
        return Err(Error::protocol("bad magic"));
    }
    match buf[4] {
        m @ (MODE_SESSION | MODE_PAIRING | MODE_NEARBY) => Ok(m),
        m => Err(Error::protocol(format!("unknown mode {m}"))),
    }
}

/// Read one length-prefixed frame into `buf` (resized to the frame length).
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> Result<()> {
    let len = r.read_u16().await? as usize;
    if len == 0 {
        return Err(Error::protocol("empty frame"));
    }
    buf.resize(len, 0);
    r.read_exact(buf).await?;
    Ok(())
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) -> Result<()> {
    if data.is_empty() || data.len() > MAX_NOISE_MSG {
        return Err(Error::protocol("frame length out of range"));
    }
    let mut out = Vec::with_capacity(2 + data.len());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    w.write_all(&out).await?;
    w.flush().await?;
    Ok(())
}
