//! Noise handshakes and the encrypted record channel.
//!
//! * Sessions between paired devices use `Noise_IK`: the initiator already knows the
//!   responder's static key; the responder learns the initiator's static key from message 1
//!   and drops the connection before replying if that key is not in its trust store, so an
//!   unknown prober learns nothing about the responder.
//! * Pairing uses `Noise_IKpsk2` where the responder's static key and the PSK both come from
//!   the QR code. Only someone who saw the QR code can complete the handshake, and the
//!   responder only learns that the initiator held the PSK when it successfully decrypts the
//!   initiator's first transport message (callers must require that before trusting).
//!
//! Message-1 payloads are replayable in IK, so they are always empty.

use crate::error::{Error, Result};
use crate::identity::{Identity, KEY_LEN, NOISE_NEARBY, NOISE_PAIRING, NOISE_SESSION};
use crate::wire::{self, MAX_RECORD, REC_REKEY};
use snow::TransportState;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};

/// Rekey the outgoing direction after this many records or this much time.
const REKEY_AFTER_RECORDS: u64 = 1 << 16;
const REKEY_AFTER_TIME: Duration = Duration::from_secs(3600);

fn params(mode: u8) -> Result<snow::params::NoiseParams> {
    let name = match mode {
        wire::MODE_PAIRING => NOISE_PAIRING,
        wire::MODE_NEARBY => NOISE_NEARBY,
        _ => NOISE_SESSION,
    };
    Ok(name.parse()?)
}

/// Run the initiator side. Writes the preamble and both handshake messages.
pub async fn initiate<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    mode: u8,
    local: &Identity,
    remote_static: &[u8; KEY_LEN],
    psk: Option<&[u8; 32]>,
) -> Result<TransportState> {
    let prologue = wire::prologue(mode);
    let mut b = snow::Builder::new(params(mode)?)
        .prologue(&prologue)?
        .local_private_key(local.private_key())?
        .remote_public_key(remote_static)?;
    if mode == wire::MODE_PAIRING {
        let psk = psk.ok_or_else(|| Error::Invalid("pairing requires a PSK".into()))?;
        b = b.psk(2, psk)?;
    }
    let mut hs = b.build_initiator()?;

    wire::write_preamble(stream, mode).await?;
    let mut buf = vec![0u8; wire::MAX_NOISE_MSG];
    let n = hs.write_message(&[], &mut buf)?;
    wire::write_frame(stream, &buf[..n]).await?;

    let mut frame = Vec::new();
    wire::read_frame(stream, &mut frame).await?;
    let mut payload = vec![0u8; wire::MAX_NOISE_MSG];
    hs.read_message(&frame, &mut payload)?;
    if !hs.is_handshake_finished() {
        return Err(Error::protocol("handshake did not finish"));
    }
    Ok(hs.into_transport_mode()?)
}

/// Run the responder side after the preamble has been read. `authorize` is called with the
/// initiator's static key before message 2 is sent; returning false aborts silently.
pub async fn respond<S, F>(
    stream: &mut S,
    mode: u8,
    local: &Identity,
    psk: Option<&[u8; 32]>,
    authorize: F,
) -> Result<(TransportState, [u8; KEY_LEN])>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8; KEY_LEN]) -> bool,
{
    let prologue = wire::prologue(mode);
    let mut b = snow::Builder::new(params(mode)?).prologue(&prologue)?.local_private_key(local.private_key())?;
    if mode == wire::MODE_PAIRING {
        let psk = psk.ok_or_else(|| Error::Invalid("pairing requires a PSK".into()))?;
        b = b.psk(2, psk)?;
    }
    let mut hs = b.build_responder()?;

    let mut frame = Vec::new();
    wire::read_frame(stream, &mut frame).await?;
    let mut payload = vec![0u8; wire::MAX_NOISE_MSG];
    hs.read_message(&frame, &mut payload)?;
    let remote: [u8; KEY_LEN] = hs
        .get_remote_static()
        .ok_or_else(|| Error::protocol("no remote static key"))?
        .try_into()
        .map_err(|_| Error::protocol("bad remote static key length"))?;
    if !authorize(&remote) {
        return Err(Error::Unauthorized);
    }
    let mut buf = vec![0u8; wire::MAX_NOISE_MSG];
    let n = hs.write_message(&[], &mut buf)?;
    wire::write_frame(stream, &buf[..n]).await?;
    if !hs.is_handshake_finished() {
        return Err(Error::protocol("handshake did not finish"));
    }
    Ok((hs.into_transport_mode()?, remote))
}

/// Result of a `Noise_XX` (nearby pairing) handshake.
pub struct XxOutcome {
    pub transport: TransportState,
    pub remote_static: [u8; KEY_LEN],
    /// Final handshake hash `h`; both sides share it only if no one tampered with the handshake.
    pub handshake_hash: Vec<u8>,
}

fn finish_xx(hs: snow::HandshakeState) -> Result<XxOutcome> {
    if !hs.is_handshake_finished() {
        return Err(Error::protocol("handshake did not finish"));
    }
    let remote_static: [u8; KEY_LEN] = hs
        .get_remote_static()
        .ok_or_else(|| Error::protocol("no remote static key"))?
        .try_into()
        .map_err(|_| Error::protocol("bad remote static key length"))?;
    let handshake_hash = hs.get_handshake_hash().to_vec();
    Ok(XxOutcome { transport: hs.into_transport_mode()?, remote_static, handshake_hash })
}

/// Nearby pairing, initiator side: preamble, then XX messages 1 (->), 2 (<-), 3 (->).
pub async fn initiate_xx<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, local: &Identity) -> Result<XxOutcome> {
    let prologue = wire::prologue(wire::MODE_NEARBY);
    let mut hs = snow::Builder::new(params(wire::MODE_NEARBY)?)
        .prologue(&prologue)?
        .local_private_key(local.private_key())?
        .build_initiator()?;
    wire::write_preamble(stream, wire::MODE_NEARBY).await?;
    let mut buf = vec![0u8; wire::MAX_NOISE_MSG];
    let mut payload = vec![0u8; wire::MAX_NOISE_MSG];
    let mut frame = Vec::new();
    let n = hs.write_message(&[], &mut buf)?;
    wire::write_frame(stream, &buf[..n]).await?;
    wire::read_frame(stream, &mut frame).await?;
    hs.read_message(&frame, &mut payload)?;
    let n = hs.write_message(&[], &mut buf)?;
    wire::write_frame(stream, &buf[..n]).await?;
    finish_xx(hs)
}

/// Nearby pairing, responder side (after the preamble has been read).
pub async fn respond_xx<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, local: &Identity) -> Result<XxOutcome> {
    let prologue = wire::prologue(wire::MODE_NEARBY);
    let mut hs = snow::Builder::new(params(wire::MODE_NEARBY)?)
        .prologue(&prologue)?
        .local_private_key(local.private_key())?
        .build_responder()?;
    let mut buf = vec![0u8; wire::MAX_NOISE_MSG];
    let mut payload = vec![0u8; wire::MAX_NOISE_MSG];
    let mut frame = Vec::new();
    wire::read_frame(stream, &mut frame).await?;
    hs.read_message(&frame, &mut payload)?;
    let n = hs.write_message(&[], &mut buf)?;
    wire::write_frame(stream, &buf[..n]).await?;
    wire::read_frame(stream, &mut frame).await?;
    hs.read_message(&frame, &mut payload)?;
    finish_xx(hs)
}

/// Split an established stream + transport state into independent reader and writer halves.
/// Exactly one task may own each half; the writer is the only place records are encrypted,
/// so nonce order always matches wire order.
pub fn split<S: AsyncRead + AsyncWrite + Send + 'static>(
    stream: S,
    ts: TransportState,
) -> (ChannelReader<ReadHalf<S>>, ChannelWriter<WriteHalf<S>>) {
    let (r, w) = tokio::io::split(stream);
    let ts = Arc::new(Mutex::new(ts));
    (
        ChannelReader { r, ts: ts.clone(), frame: Vec::new(), plain: vec![0u8; wire::MAX_NOISE_MSG] },
        ChannelWriter {
            w,
            ts,
            cipher: vec![0u8; wire::MAX_NOISE_MSG],
            since_rekey: 0,
            last_rekey: Instant::now(),
        },
    )
}

pub struct ChannelWriter<W> {
    w: W,
    ts: Arc<Mutex<TransportState>>,
    cipher: Vec<u8>,
    since_rekey: u64,
    last_rekey: Instant,
}

impl<W: AsyncWrite + Unpin> ChannelWriter<W> {
    pub async fn send_record(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        self.send_raw(kind, body).await?;
        self.since_rekey += 1;
        if self.since_rekey >= REKEY_AFTER_RECORDS || self.last_rekey.elapsed() >= REKEY_AFTER_TIME {
            // Announce under the old key, then switch.
            self.send_raw(REC_REKEY, &[]).await?;
            self.ts.lock().expect("transport lock").rekey_outgoing();
            self.since_rekey = 0;
            self.last_rekey = Instant::now();
        }
        Ok(())
    }

    async fn send_raw(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        if body.len() + 1 > MAX_RECORD {
            return Err(Error::protocol("record too large"));
        }
        let mut plain = Vec::with_capacity(body.len() + 1);
        plain.push(kind);
        plain.extend_from_slice(body);
        let n = self.ts.lock().expect("transport lock").write_message(&plain, &mut self.cipher)?;
        wire::write_frame(&mut self.w, &self.cipher[..n]).await
    }

    pub async fn shutdown(&mut self) {
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut self.w).await;
    }
}

pub struct ChannelReader<R> {
    r: R,
    ts: Arc<Mutex<TransportState>>,
    frame: Vec<u8>,
    plain: Vec<u8>,
}

impl<R: AsyncRead + Unpin> ChannelReader<R> {
    /// Receive the next non-rekey record as (kind, body).
    pub async fn recv_record(&mut self) -> Result<(u8, Vec<u8>)> {
        loop {
            wire::read_frame(&mut self.r, &mut self.frame).await?;
            let n = self.ts.lock().expect("transport lock").read_message(&self.frame, &mut self.plain)?;
            if n == 0 {
                return Err(Error::protocol("empty record"));
            }
            let kind = self.plain[0];
            if kind == REC_REKEY {
                self.ts.lock().expect("transport lock").rekey_incoming();
                continue;
            }
            return Ok((kind, self.plain[1..n].to_vec()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{MODE_PAIRING, MODE_SESSION, REC_CONTROL};

    async fn pair_up(
        mode: u8,
        psk_i: Option<[u8; 32]>,
        psk_r: Option<[u8; 32]>,
        allow: bool,
    ) -> (Result<TransportState>, Result<(TransportState, [u8; 32])>, Identity) {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let b_pub = *b.public_key();
        let (mut s1, mut s2) = tokio::io::duplex(1 << 17);
        let resp = tokio::spawn(async move {
            let m = wire::read_preamble(&mut s2).await.unwrap();
            assert_eq!(m, mode);
            // Dropping the stream on return mirrors the engine closing the TCP connection.
            respond(&mut s2, m, &b, psk_r.as_ref(), |_| allow).await
        });
        let i = initiate(&mut s1, mode, &a, &b_pub, psk_i.as_ref()).await;
        let r = resp.await.unwrap();
        (i, r, a)
    }

    #[tokio::test]
    async fn ik_session_handshake_and_records() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (b_pub, a_pub) = (*b.public_key(), *a.public_key());
        let (mut s1, mut s2) = tokio::io::duplex(1 << 17);
        let resp = tokio::spawn(async move {
            let m = wire::read_preamble(&mut s2).await.unwrap();
            let (ts, remote) = respond(&mut s2, m, &b, None, |_| true).await.unwrap();
            assert_eq!(remote, a_pub);
            let (mut r, mut w) = split(s2, ts);
            let (k, body) = r.recv_record().await.unwrap();
            w.send_record(k, &body).await.unwrap();
            // keep the halves alive until the other side reads
            r.recv_record().await.ok();
        });
        let ts = initiate(&mut s1, MODE_SESSION, &a, &b_pub, None).await.unwrap();
        let (mut r, mut w) = split(s1, ts);
        w.send_record(REC_CONTROL, b"hello").await.unwrap();
        assert_eq!(r.recv_record().await.unwrap(), (REC_CONTROL, b"hello".to_vec()));
        drop(w);
        drop(r);
        resp.await.unwrap();
    }

    #[tokio::test]
    async fn unauthorized_initiator_is_rejected() {
        let (i, r, _) = pair_up(MODE_SESSION, None, None, false).await;
        assert!(matches!(r, Err(Error::Unauthorized)));
        assert!(i.is_err());
    }

    #[tokio::test]
    async fn pairing_with_wrong_psk_fails_for_initiator() {
        let (i, r, _) = pair_up(MODE_PAIRING, Some([1; 32]), Some([2; 32]), true).await;
        // The responder cannot tell yet (psk2), but the initiator rejects message 2.
        assert!(r.is_ok());
        assert!(i.is_err());
    }

    #[tokio::test]
    async fn pairing_with_right_psk_succeeds() {
        let (i, r, a) = pair_up(MODE_PAIRING, Some([7; 32]), Some([7; 32]), true).await;
        assert!(i.is_ok());
        assert_eq!(&r.unwrap().1, a.public_key());
    }

    #[tokio::test]
    async fn xx_handshake_agrees_on_hash_and_keys() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let (a_pub, b_pub) = (*a.public_key(), *b.public_key());
        let (mut s1, mut s2) = tokio::io::duplex(1 << 17);
        let resp = tokio::spawn(async move {
            assert_eq!(wire::read_preamble(&mut s2).await.unwrap(), wire::MODE_NEARBY);
            respond_xx(&mut s2, &b).await.unwrap()
        });
        let i = initiate_xx(&mut s1, &a).await.unwrap();
        let r = resp.await.unwrap();
        assert_eq!(i.handshake_hash, r.handshake_hash);
        assert_eq!(i.remote_static, b_pub);
        assert_eq!(r.remote_static, a_pub);
    }

    #[tokio::test]
    async fn rekey_keeps_channel_working() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let b_pub = *b.public_key();
        let (mut s1, mut s2) = tokio::io::duplex(1 << 20);
        let resp = tokio::spawn(async move {
            let m = wire::read_preamble(&mut s2).await.unwrap();
            let (ts, _) = respond(&mut s2, m, &b, None, |_| true).await.unwrap();
            let (mut r, _w) = split(s2, ts);
            let mut count = 0u64;
            while let Ok((_, body)) = r.recv_record().await {
                assert_eq!(body, count.to_be_bytes());
                count += 1;
            }
            count
        });
        let ts = initiate(&mut s1, MODE_SESSION, &a, &b_pub, None).await.unwrap();
        let (_r, mut w) = split(s1, ts);
        w.since_rekey = REKEY_AFTER_RECORDS - 3; // force a rekey soon
        for i in 0..10u64 {
            w.send_record(REC_CONTROL, &i.to_be_bytes()).await.unwrap();
        }
        w.shutdown().await;
        drop(w);
        drop(_r);
        assert_eq!(resp.await.unwrap(), 10);
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use crate::wire::MODE_SESSION;

    /// cargo test --release -p anybridge-core bench_channel -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn bench_channel() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let b_pub = *b.public_key();
        let (mut s1, mut s2) = tokio::io::duplex(4 << 20);
        const N: usize = 4096;
        let resp = tokio::spawn(async move {
            let m = wire::read_preamble(&mut s2).await.unwrap();
            let (ts, _) = respond(&mut s2, m, &b, None, |_| true).await.unwrap();
            let (mut r, _w) = split(s2, ts);
            let mut n = 0;
            while n < N {
                r.recv_record().await.unwrap();
                n += 1;
            }
        });
        let ts = initiate(&mut s1, MODE_SESSION, &a, &b_pub, None).await.unwrap();
        let (_r, mut w) = split(s1, ts);
        let body = vec![7u8; wire::MAX_RECORD - 1];
        let t = Instant::now();
        for _ in 0..N {
            w.send_record(0x10, &body).await.unwrap();
        }
        resp.await.unwrap();
        let secs = t.elapsed().as_secs_f64();
        eprintln!("channel: {:.0} MB/s", (N * body.len()) as f64 / secs / 1e6);

        let mut h = sha2::Sha256::new();
        use sha2::Digest;
        let t = Instant::now();
        for _ in 0..N {
            h.update(&body);
        }
        let _ = h.finalize();
        eprintln!("sha256: {:.0} MB/s", (N * body.len()) as f64 / t.elapsed().as_secs_f64() / 1e6);
    }
}
