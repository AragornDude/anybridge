//! One authenticated connection to a peer: a reader task and a writer task.
//!
//! The writer is the only task that encrypts, so nonce order always matches wire order.
//! Control messages share one bounded queue; heartbeats run every 15 s and a session with
//! no inbound traffic for 50 s is considered dead.

use crate::error::{Error, Result};
use crate::identity::DeviceId;
use crate::messages::Message;
use crate::net::TransportKind;
use crate::noise::{ChannelReader, ChannelWriter};
use crate::wire::{REC_CONTROL, REC_DATAGRAM, REC_STREAM};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(50);
const OUTBOUND_QUEUE: usize = 256;
/// Real-time data must not queue up: a few frames of slack, then drop.
const DATAGRAM_QUEUE: usize = 6;
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Bulk stream records waiting for the writer (each up to ~64 KiB). Small, so senders feel
/// backpressure from the link instead of buffering whole files in memory.
const STREAM_QUEUE: usize = 4;
/// A stream send that cannot make progress for this long means the link is stuck.
const STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BAD_MESSAGES: u32 = 32;

pub enum Outbound {
    Msg(Message),
    Close(String),
}

#[derive(Clone, Debug)]
pub struct SessionMeta {
    pub id: u64,
    pub peer: DeviceId,
    pub kind: TransportKind,
    /// Human-readable remote endpoint ("192.168.1.5:41717", "bt:AA:BB:...").
    pub remote: String,
    /// Our local IP for TCP sessions; the session is closed as soon as it disappears.
    pub local_ip: Option<std::net::IpAddr>,
    /// Which side dialed. Used for deterministic tie-breaking.
    pub initiator: DeviceId,
    pub created: Instant,
}

#[derive(Clone)]
pub struct SessionHandle {
    pub meta: SessionMeta,
    tx: mpsc::Sender<Outbound>,
    dgram: mpsc::Sender<Vec<u8>>,
    stream: mpsc::Sender<Vec<u8>>,
    cancel: CancellationToken,
}

impl SessionHandle {
    /// Queue a datagram record (channel || payload); false if dropped.
    pub fn try_send_datagram(&self, body: Vec<u8>) -> bool {
        self.dgram.try_send(body).is_ok()
    }

    /// Queue a stream record (channel || payload), waiting while the link is busy.
    pub async fn send_stream(&self, body: Vec<u8>) -> Result<()> {
        tokio::select! {
            r = tokio::time::timeout(STREAM_SEND_TIMEOUT, self.stream.send(body)) => {
                r?.map_err(|_| Error::protocol("session closed"))
            }
            _ = self.cancel.cancelled() => Err(Error::protocol("session closed")),
        }
    }

    pub fn try_send(&self, m: Message) -> bool {
        self.tx.try_send(Outbound::Msg(m)).is_ok()
    }

    pub async fn send(&self, m: Message) -> Result<()> {
        tokio::time::timeout(SEND_TIMEOUT, self.tx.send(Outbound::Msg(m)))
            .await?
            .map_err(|_| Error::protocol("session closed"))
    }

    /// Send Bye (best effort) and shut the session down.
    pub fn close(&self, reason: &str) {
        if self.tx.try_send(Outbound::Close(reason.to_string())).is_err() {
            self.cancel.cancel();
        }
        // Do not let a stuck writer keep the session alive.
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            cancel.cancel();
        });
    }

    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

pub trait SessionEvents: Send + Sync + 'static {
    fn on_message(&self, meta: &SessionMeta, msg: Message);
    /// A datagram record (channel || payload) arrived over the stream.
    fn on_datagram(&self, meta: &SessionMeta, body: Vec<u8>);
    /// A plugin stream record (channel || payload) arrived. Called in order, on the reader
    /// task: must not block.
    fn on_stream(&self, meta: &SessionMeta, body: Vec<u8>);
    /// Called exactly once when the session ends for any reason. `peer_reason` is the
    /// reason the peer gave in its Bye, if it closed the session deliberately.
    fn on_closed(&self, meta: &SessionMeta, peer_reason: Option<&str>);
}

pub fn spawn<R, W>(
    meta: SessionMeta,
    mut reader: ChannelReader<R>,
    mut writer: ChannelWriter<W>,
    events: Arc<dyn SessionEvents>,
    parent: &CancellationToken,
) -> SessionHandle
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Outbound>(OUTBOUND_QUEUE);
    let (dgram, mut dgram_rx) = mpsc::channel::<Vec<u8>>(DATAGRAM_QUEUE);
    let (stream, mut stream_rx) = mpsc::channel::<Vec<u8>>(STREAM_QUEUE);
    let cancel = parent.child_token();

    // Writer.
    {
        let cancel = cancel.clone();
        let peer = meta.peer;
        tokio::spawn(async move {
            let mut hb = tokio::time::interval(HEARTBEAT_INTERVAL);
            hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            hb.tick().await;
            let mut n = 0u64;
            loop {
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    m = rx.recv() => match m {
                        Some(Outbound::Msg(m)) => send_msg(&mut writer, &m).await,
                        Some(Outbound::Close(reason)) => {
                            let _ = send_msg(&mut writer, &Message::Bye { reason }).await;
                            break;
                        }
                        None => break,
                    },
                    d = dgram_rx.recv() => match d {
                        Some(body) => writer.send_record(REC_DATAGRAM, &body).await,
                        None => break,
                    },
                    _ = hb.tick() => {
                        n += 1;
                        send_msg(&mut writer, &Message::Heartbeat { n }).await
                    }
                    s = stream_rx.recv() => match s {
                        Some(body) => writer.send_record(REC_STREAM, &body).await,
                        None => break,
                    },
                };
                if let Err(e) = res {
                    tracing::debug!("session {} write failed: {e}", peer.short());
                    break;
                }
            }
            writer.shutdown().await;
            cancel.cancel();
        });
    }

    // Reader.
    {
        let cancel = cancel.clone();
        let meta = meta.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut bad = 0u32;
            let mut peer_reason: Option<String> = None;
            loop {
                let rec = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = tokio::time::timeout(IDLE_TIMEOUT, reader.recv_record()) => r,
                };
                let (kind, body) = match rec {
                    Err(_) => {
                        tracing::info!("session {} timed out", meta.peer.short());
                        break;
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("session {} read ended: {e}", meta.peer.short());
                        break;
                    }
                    Ok(Ok(r)) => r,
                };
                if kind == REC_DATAGRAM {
                    events.on_datagram(&meta, body);
                    continue;
                }
                if kind == REC_STREAM {
                    events.on_stream(&meta, body);
                    continue;
                }
                if kind != REC_CONTROL {
                    tracing::debug!("ignoring record kind {kind:#x}");
                    continue;
                }
                match Message::decode(&body) {
                    Ok(Message::Heartbeat { n }) => {
                        let _ = tx.try_send(Outbound::Msg(Message::HeartbeatAck { n }));
                    }
                    Ok(Message::HeartbeatAck { .. }) => {}
                    Ok(Message::Bye { reason }) => {
                        tracing::info!("session {} closed by peer: {reason}", meta.peer.short());
                        peer_reason = Some(reason);
                        break;
                    }
                    Ok(m) => events.on_message(&meta, m),
                    Err(e) => {
                        // Possibly a message type from a newer peer; tolerate a few.
                        bad += 1;
                        tracing::debug!("undecodable control message from {}: {e}", meta.peer.short());
                        if bad > MAX_BAD_MESSAGES {
                            tracing::warn!("too many bad messages from {}, closing", meta.peer.short());
                            break;
                        }
                    }
                }
            }
            cancel.cancel();
            events.on_closed(&meta, peer_reason.as_deref());
        });
    }

    SessionHandle { meta, tx, dgram, stream, cancel }
}

async fn send_msg<W: AsyncWrite + Unpin>(w: &mut ChannelWriter<W>, m: &Message) -> Result<()> {
    w.send_record(REC_CONTROL, &m.encode()?).await
}

/// Read control records until a decodable message arrives (used during pairing, before a
/// full session exists).
pub async fn recv_message<R: AsyncRead + Unpin>(r: &mut ChannelReader<R>) -> Result<Message> {
    loop {
        let (kind, body) = r.recv_record().await?;
        if kind == REC_CONTROL {
            return Message::decode(&body);
        }
    }
}

pub async fn send_message<W: AsyncWrite + Unpin>(w: &mut ChannelWriter<W>, m: &Message) -> Result<()> {
    send_msg(w, m).await
}

/// Deterministic choice between an existing session and a new one to the same peer. Both
/// sides evaluate this independently and must agree:
/// 1. a dead existing session is always replaced;
/// 2. two sessions dialed by different sides within a short window (simultaneous dial):
///    keep the higher-priority transport, then the one dialed by the higher DeviceId;
/// 3. otherwise the new session wins if it is at least as good (newer / promotion);
/// 4. a *lower*-priority session wins only if the peer dialed it. A peer only dials a
///    worse path when it has no working session at all (e.g. its Wi-Fi just dropped), so
///    our "better" session is already dead even though our idle timer hasn't noticed yet.
pub fn should_replace(
    existing: &SessionMeta,
    existing_closed: bool,
    new: &SessionMeta,
    local: DeviceId,
    now: Instant,
) -> bool {
    const SIMULTANEOUS_WINDOW: Duration = Duration::from_secs(10);
    if existing_closed {
        return true;
    }
    let (ep, np) = (existing.kind.priority(), new.kind.priority());
    if existing.initiator != new.initiator && now.duration_since(existing.created) < SIMULTANEOUS_WINDOW {
        if ep != np {
            return np > ep;
        }
        return new.initiator == local.max(new.peer);
    }
    if np >= ep {
        return true;
    }
    new.initiator != local
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: u64, peer: DeviceId, kind: TransportKind, initiator: DeviceId, created: Instant) -> SessionMeta {
        SessionMeta { id, peer, kind, remote: "127.0.0.1:1".into(), local_ip: None, initiator, created }
    }

    #[test]
    fn simultaneous_dial_converges_on_both_sides() {
        let a = DeviceId([1; 32]);
        let b = DeviceId([2; 32]); // higher
        let now = Instant::now();
        // On A: session dialed by A (to B) and session dialed by B.
        let a_out = meta(1, b, TransportKind::Lan, a, now);
        let a_in = meta(2, b, TransportKind::Lan, b, now);
        // On B: mirror images.
        let b_out = meta(3, a, TransportKind::Lan, b, now);
        let b_in = meta(4, a, TransportKind::Lan, a, now);
        // Whatever arrival order, both keep the session dialed by B.
        assert!(should_replace(&a_out, false, &a_in, a, now));
        assert!(!should_replace(&a_in, false, &a_out, a, now));
        assert!(!should_replace(&b_out, false, &b_in, b, now));
        assert!(should_replace(&b_in, false, &b_out, b, now));
    }

    #[test]
    fn peer_falling_back_to_bluetooth_replaces_our_stale_lan_session() {
        let a = DeviceId([1; 32]);
        let b = DeviceId([2; 32]);
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(60);
        // We (a) still think the LAN session is fine; b lost Wi-Fi and dials over Bluetooth.
        let lan = meta(1, b, TransportKind::Lan, a, t0);
        let bt_from_peer = meta(2, b, TransportKind::Bluetooth, b, later);
        assert!(should_replace(&lan, false, &bt_from_peer, a, later));
        // On b's side it is b's own dial after its LAN session was closed: also accepted.
        let lan_b = meta(3, a, TransportKind::Lan, a, t0);
        let bt_own = meta(4, a, TransportKind::Bluetooth, b, later);
        assert!(should_replace(&lan_b, true, &bt_own, b, later));
    }

    #[test]
    fn simultaneous_dial_on_different_transports_keeps_the_better_one() {
        let a = DeviceId([1; 32]);
        let b = DeviceId([2; 32]);
        let now = Instant::now();
        let lan_by_a = meta(1, b, TransportKind::Lan, a, now);
        let bt_by_b = meta(2, b, TransportKind::Bluetooth, b, now);
        assert!(!should_replace(&lan_by_a, false, &bt_by_b, a, now));
        assert!(should_replace(&bt_by_b, false, &lan_by_a, a, now));
    }

    #[test]
    fn promotion_and_demotion() {
        let a = DeviceId([1; 32]);
        let b = DeviceId([2; 32]);
        let now = Instant::now();
        let ts = meta(1, b, TransportKind::Tailscale, a, now);
        let lan = meta(2, b, TransportKind::Lan, a, now);
        assert!(should_replace(&ts, false, &lan, a, now));
        assert!(!should_replace(&lan, false, &ts, a, now));
        assert!(should_replace(&lan, true, &ts, a, now));
    }
}
