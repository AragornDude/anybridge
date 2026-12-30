//! `core.files`: fast, resumable, verified file transfer.
//!
//! Data rides the session's ordered stream channel (inside the Noise session, so it is
//! encrypted and authenticated hop by hop). On top of that:
//! * **Flow control** – the sender keeps at most [`WINDOW`] bytes un-acknowledged; the
//!   receiver acknowledges only what it has written, so memory stays bounded on both ends.
//! * **Resume** – the receiver writes into a partial file that survives disconnects (and
//!   restarts); after any reconnect or transport switch the sender re-offers and continues
//!   from whatever the receiver already has.
//! * **Verification** – the sender streams a SHA-256 of the whole file; the receiver only
//!   makes the file visible if its own hash matches.
//! * **Untrusted input** – names are sanitized, sizes are checked against free space, and a
//!   peer that ignores flow control is cut off.

pub mod dirstore;
pub mod names;
pub mod proto;

use anybridge_core::DeviceId;
use anybridge_core::error::{Error, Result};
use anybridge_core::messages::Direction;
use anybridge_core::plugins::{Plugin, PluginCtx, PluginHost, STREAM_FILES};
use anybridge_core::trust::Acl;
use proto::{CHUNK, Msg};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

pub const PLUGIN_ID: &str = "core.files";
pub const PLUGIN_VERSION: u32 = 1;

/// Max un-acknowledged bytes in flight per transfer.
pub const WINDOW: u64 = 16 << 20;
/// The receiver acknowledges at least this often.
const ACK_EVERY: u64 = 1 << 20;
/// A sender that pushes more than this beyond the last ack is ignoring flow control.
const MAX_QUEUED: u64 = WINDOW + (8 << 20);
/// Chunks read from disk per blocking call.
const READ_BATCH: usize = 16;
const OFFER_TIMEOUT: Duration = Duration::from_secs(30);
/// No acknowledgement progress for this long while data is outstanding: re-offer.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETE_TIMEOUT: Duration = Duration::from_secs(60);
/// Sender keeps a hash snapshot this often so resuming doesn't re-read the whole file.
const CHECKPOINT_EVERY: u64 = 64 << 20;
const MAX_INCOMING_PER_PEER: usize = 4;
/// Keep this much space free on the receiving disk.
const FREE_SPACE_MARGIN: u64 = 64 << 20;
/// Incoming partial files nobody resumed for this long are deleted.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// An idle incoming transfer releases its writer thread after this long (the partial file
/// stays and can still be resumed).
const WRITER_IDLE: Duration = Duration::from_secs(3600);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const KEEP_FINISHED: usize = 50;

// ------------------------------------------------------------------------------ host API

/// Where incoming files go. Implemented per platform (plain directory on Linux, MediaStore /
/// Storage Access Framework on Android).
pub trait IncomingStore: Send + Sync + 'static {
    /// Start a new, invisible partial file for `name` (already sanitized). Returns an opaque
    /// token (persisted so the transfer can resume after a restart) and the open file.
    fn create(&self, name: &str, size: u64) -> io::Result<(String, File)>;
    /// Reopen a partial file created earlier, possibly by a previous process.
    fn reopen(&self, token: &str) -> io::Result<File>;
    /// Make the completed file visible as `name` (or a non-colliding variant). Returns a
    /// user-facing location (path or URI).
    fn finish(&self, token: &str, name: &str) -> io::Result<String>;
    /// Delete a partial file.
    fn discard(&self, token: &str);
    /// Free space where new files go, if known.
    fn free_space(&self) -> Option<u64>;
}

pub trait TransferObserver: Send + Sync + 'static {
    fn on_transfer(&self, t: &TransferInfo);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Queued,
    /// Waiting for the other device to (re)connect; resumes automatically.
    Waiting,
    Active,
    Done,
    Failed,
    Cancelled,
}

impl TransferState {
    pub fn is_finished(self) -> bool {
        matches!(self, TransferState::Done | TransferState::Failed | TransferState::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInfo {
    /// Local handle, unique within this process (use it to cancel).
    pub id: u64,
    pub peer_id: String,
    pub peer_name: String,
    pub incoming: bool,
    pub file_name: String,
    pub size: u64,
    /// Bytes confirmed written on the receiving side.
    pub transferred: u64,
    pub bytes_per_sec: u64,
    pub state: TransferState,
    /// Where a received file was saved.
    pub location: Option<String>,
    pub error: Option<String>,
}

// ------------------------------------------------------------------------------ plugin

#[derive(Clone)]
pub struct FilesPlugin {
    sh: Arc<Shared>,
}

struct Shared {
    host: OnceLock<PluginHost>,
    rt: OnceLock<tokio::runtime::Handle>,
    store: Arc<dyn IncomingStore>,
    observer: Arc<dyn TransferObserver>,
    partials: Mutex<Partials>,
    st: Mutex<St>,
    next_handle: AtomicU64,
}

#[derive(Default)]
struct St {
    senders: HashMap<DeviceId, mpsc::UnboundedSender<OutCmd>>,
    incoming: HashMap<(DeviceId, u64), Incoming>,
    /// Incoming transfers that completed in this process: answers a re-offer whose
    /// Complete got lost in a disconnect.
    completed: HashSet<(DeviceId, u64)>,
    tracked: Vec<Tracked>,
}

struct Tracked {
    info: TransferInfo,
    key: Key,
    last_emit: Instant,
    rate_at: (Instant, u64),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    incoming: bool,
    peer: DeviceId,
    id: u64,
}

struct Incoming {
    tx: std_mpsc::Sender<WMsg>,
    queued: Arc<AtomicU64>,
}

enum OutCmd {
    Enqueue(Job),
    Ctl(Msg),
    Session(Option<u64>),
    Cancel(u64),
}

struct Job {
    handle: u64,
    id: u64,
    name: String,
    size: u64,
    file: File,
    modified: Option<SystemTime>,
}

enum WMsg {
    Data(Vec<u8>),
    Done([u8; 32]),
    Sync(oneshot::Sender<u64>),
    Cancel,
}

impl FilesPlugin {
    pub fn new(store: Arc<dyn IncomingStore>, observer: Arc<dyn TransferObserver>) -> Self {
        FilesPlugin {
            sh: Arc::new(Shared {
                host: OnceLock::new(),
                rt: OnceLock::new(),
                store,
                observer,
                partials: Mutex::new(Partials::default()),
                st: Mutex::new(St::default()),
                next_handle: AtomicU64::new(1),
            }),
        }
    }

    /// Queue `file` for sending to `peer` as `name`. Must be called inside a tokio runtime.
    /// Files to the same device go one after another.
    pub fn send_file(&self, peer: DeviceId, name: &str, file: File) -> Result<u64> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(Error::Invalid(format!("{name} is not a regular file")));
        }
        let sh = &self.sh;
        sh.runtime();
        let host = sh.host.get().ok_or_else(|| Error::NotFound("engine not started".into()))?;
        let peer_name = host.peer_name(&peer).ok_or_else(|| Error::NotFound("no such paired device".into()))?;
        let name = names::sanitize(name);
        let handle = sh.next_handle.fetch_add(1, Ordering::Relaxed);
        let job = Job { handle, id: rand::random(), name: name.clone(), size: meta.len(), file, modified: meta.modified().ok() };
        let info = TransferInfo {
            id: handle,
            peer_id: peer.to_hex(),
            peer_name,
            incoming: false,
            file_name: name,
            size: job.size,
            transferred: 0,
            bytes_per_sec: 0,
            state: TransferState::Queued,
            location: None,
            error: None,
        };
        sh.track(Key { incoming: false, peer, id: job.id }, info);
        let tx = {
            let mut st = sh.st.lock().expect("files lock");
            match st.senders.get(&peer).filter(|t| !t.is_closed()) {
                Some(t) => t.clone(),
                None => {
                    let (tx, rx) = mpsc::unbounded_channel();
                    st.senders.insert(peer, tx.clone());
                    sh.runtime().spawn(sender_task(Arc::downgrade(sh), peer, rx));
                    tx
                }
            }
        };
        let _ = tx.send(OutCmd::Enqueue(job));
        Ok(handle)
    }

    /// Cancel a transfer by handle (either direction). Returns false if unknown/finished.
    pub fn cancel(&self, handle: u64) -> bool {
        let sh = &self.sh;
        let key = {
            let st = sh.st.lock().expect("files lock");
            st.tracked.iter().find(|t| t.info.id == handle && !t.info.state.is_finished()).map(|t| t.key)
        };
        let Some(key) = key else { return false };
        if key.incoming {
            let inc = sh.st.lock().expect("files lock").incoming.remove(&(key.peer, key.id));
            if let Some(inc) = inc {
                let _ = inc.tx.send(WMsg::Cancel);
            } else {
                // Not running (e.g. paused): drop its partial directly.
                if let Some(p) = sh.partials.lock().expect("partials lock").remove(&key.peer, key.id) {
                    sh.store.discard(&p.token);
                    sh.save_partials();
                }
            }
            sh.send(key.peer, Msg::CancelByReceiver { id: key.id, reason: "cancelled".into() });
            sh.finish(key, TransferState::Cancelled, None, None);
        } else {
            let tx = sh.st.lock().expect("files lock").senders.get(&key.peer).cloned();
            match tx {
                Some(tx) => {
                    let _ = tx.send(OutCmd::Cancel(handle));
                }
                None => sh.finish(key, TransferState::Cancelled, None, None),
            }
        }
        true
    }

    /// Active transfers first, then recently finished ones (newest first).
    pub fn transfers(&self) -> Vec<TransferInfo> {
        let st = self.sh.st.lock().expect("files lock");
        let mut v: Vec<TransferInfo> = st.tracked.iter().map(|t| t.info.clone()).collect();
        v.sort_by_key(|t| (t.state.is_finished(), std::cmp::Reverse(t.id)));
        v
    }

    /// Forget finished transfers.
    pub fn clear_finished(&self) {
        self.sh.st.lock().expect("files lock").tracked.retain(|t| !t.info.state.is_finished());
    }
}

impl Plugin for FilesPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }
    fn versions(&self) -> &'static [u32] {
        &[PLUGIN_VERSION]
    }
    fn direction(&self) -> Direction {
        Direction::Both
    }
    fn default_acl(&self) -> Acl {
        Acl { allow_send: true, allow_receive: true }
    }
    fn handle(&self, _ctx: &PluginCtx, _version: u32, _msg_type: &str, _payload: &[u8]) -> Result<()> {
        Ok(()) // everything travels on the stream channel
    }
    fn stream_channel(&self) -> Option<u8> {
        Some(STREAM_FILES)
    }
    fn attach(&self, host: PluginHost) {
        if let Some(dir) = host.data_dir() {
            let mut p = Partials::load(dir.join("incoming-partials.json"));
            let stale = p.prune(PARTIAL_MAX_AGE);
            for e in &stale {
                self.sh.store.discard(&e.token);
            }
            if !stale.is_empty() {
                tracing::info!("discarded {} stale partial download(s)", stale.len());
                p.save();
            }
            *self.sh.partials.lock().expect("partials lock") = p;
        }
        let _ = self.sh.host.set(host);
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            let _ = self.sh.rt.set(h);
        }
    }
    fn session_changed(&self, ctx: &PluginCtx, session_id: Option<u64>) {
        let sh = &self.sh;
        sh.runtime();
        if let Some(tx) = sh.st.lock().expect("files lock").senders.get(&ctx.peer) {
            let _ = tx.send(OutCmd::Session(session_id));
        }
        if session_id.is_none() {
            // Incoming transfers from this peer pause until it re-offers.
            let keys: Vec<Key> = {
                let st = sh.st.lock().expect("files lock");
                st.tracked
                    .iter()
                    .filter(|t| t.key.incoming && t.key.peer == ctx.peer && t.info.state == TransferState::Active)
                    .map(|t| t.key)
                    .collect()
            };
            for k in keys {
                sh.update(k, true, |i| {
                    i.state = TransferState::Waiting;
                    i.bytes_per_sec = 0;
                });
            }
        }
    }
    fn handle_stream(&self, ctx: &PluginCtx, session_id: u64, payload: Vec<u8>) {
        let sh = &self.sh;
        sh.runtime();
        let Some(msg) = Msg::decode(&payload) else {
            tracing::debug!("undecodable file record from {}", ctx.peer.short());
            return;
        };
        let peer = ctx.peer;
        match msg {
            Msg::Data { id, .. } => {
                let st = sh.st.lock().expect("files lock");
                let Some(inc) = st.incoming.get(&(peer, id)) else { return };
                let n = payload.len() as u64;
                if inc.queued.fetch_add(n, Ordering::AcqRel) + n > MAX_QUEUED {
                    drop(st);
                    tracing::warn!("{} ignored flow control; cancelling transfer", peer.short());
                    sh.abort_incoming(peer, id, "the sender ignored flow control");
                    return;
                }
                let _ = inc.tx.send(WMsg::Data(payload));
            }
            Msg::Done { id, sha256 } => {
                if let Some(inc) = sh.st.lock().expect("files lock").incoming.get(&(peer, id)) {
                    let _ = inc.tx.send(WMsg::Done(sha256));
                }
            }
            Msg::Offer { id, size, name } => {
                let sh = self.sh.clone();
                let peer_name = ctx.peer_name.clone();
                let rt = sh.runtime().clone();
                rt.spawn(async move { sh.on_offer(peer, peer_name, session_id, id, size, name).await });
            }
            Msg::CancelBySender { id, reason } => {
                let inc = sh.st.lock().expect("files lock").incoming.remove(&(peer, id));
                if let Some(inc) = inc {
                    let _ = inc.tx.send(WMsg::Cancel);
                }
                let reason = if reason.is_empty() || reason == "cancelled" { "cancelled by sender".to_string() } else { reason };
                sh.finish(Key { incoming: true, peer, id }, TransferState::Cancelled, None, Some(reason));
            }
            m @ (Msg::Accept { .. }
            | Msg::Reject { .. }
            | Msg::Ack { .. }
            | Msg::Complete { .. }
            | Msg::Failed { .. }
            | Msg::CancelByReceiver { .. }) => {
                if let Some(tx) = sh.st.lock().expect("files lock").senders.get(&peer) {
                    let _ = tx.send(OutCmd::Ctl(m));
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------ shared

impl Shared {
    fn runtime(&self) -> &tokio::runtime::Handle {
        if self.rt.get().is_none()
            && let Ok(h) = tokio::runtime::Handle::try_current()
        {
            let _ = self.rt.set(h);
        }
        self.rt.get().expect("core.files used outside a tokio runtime")
    }

    fn host(&self) -> &PluginHost {
        self.host.get().expect("attached")
    }

    /// Fire-and-forget control record on the current session.
    fn send(&self, peer: DeviceId, msg: Msg) {
        let host = self.host().clone();
        self.runtime().spawn(async move {
            let _ = host.send_stream(&peer, PLUGIN_ID, None, &msg.encode()).await;
        });
    }

    fn track(&self, key: Key, info: TransferInfo) {
        {
            let mut st = self.st.lock().expect("files lock");
            st.tracked.retain(|t| t.key != key);
            st.tracked.push(Tracked { info: info.clone(), key, last_emit: Instant::now(), rate_at: (Instant::now(), info.transferred) });
            // Bound history.
            let finished = st.tracked.iter().filter(|t| t.info.state.is_finished()).count();
            if finished > KEEP_FINISHED {
                let mut drop_n = finished - KEEP_FINISHED;
                st.tracked.retain(|t| {
                    if drop_n > 0 && t.info.state.is_finished() {
                        drop_n -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        self.observer.on_transfer(&info);
    }

    /// Mutate a tracked transfer and notify (progress-only updates are rate limited).
    fn update(&self, key: Key, important: bool, f: impl FnOnce(&mut TransferInfo)) {
        let out = {
            let mut st = self.st.lock().expect("files lock");
            let Some(t) = st.tracked.iter_mut().find(|t| t.key == key) else { return };
            f(&mut t.info);
            let now = Instant::now();
            let dt = now.duration_since(t.rate_at.0);
            if dt >= Duration::from_secs(1) {
                let delta = t.info.transferred.saturating_sub(t.rate_at.1);
                let rate = (delta as f64 / dt.as_secs_f64()) as u64;
                t.info.bytes_per_sec = if t.info.bytes_per_sec == 0 { rate } else { (t.info.bytes_per_sec + rate) / 2 };
                t.rate_at = (now, t.info.transferred);
            }
            if !important && now.duration_since(t.last_emit) < PROGRESS_INTERVAL {
                None
            } else {
                t.last_emit = now;
                Some(t.info.clone())
            }
        };
        if let Some(info) = out {
            self.observer.on_transfer(&info);
        }
    }

    fn progress(&self, key: Key, transferred: u64) {
        self.update(key, false, |i| {
            i.transferred = transferred;
            i.state = TransferState::Active;
        });
    }

    fn finish(&self, key: Key, state: TransferState, location: Option<String>, error: Option<String>) {
        self.update(key, true, |i| {
            if i.state.is_finished() {
                return;
            }
            i.state = state;
            i.bytes_per_sec = 0;
            if state == TransferState::Done {
                i.transferred = i.size;
            }
            i.location = location;
            i.error = error;
        });
    }

    fn save_partials(&self) {
        self.partials.lock().expect("partials lock").save();
    }

    fn abort_incoming(&self, peer: DeviceId, id: u64, reason: &str) {
        let inc = self.st.lock().expect("files lock").incoming.remove(&(peer, id));
        if let Some(inc) = inc {
            let _ = inc.tx.send(WMsg::Cancel);
        }
        self.send(peer, Msg::CancelByReceiver { id, reason: reason.into() });
        self.finish(Key { incoming: true, peer, id }, TransferState::Failed, None, Some(reason.into()));
    }

    // -------------------------------------------------------------------------- receiving

    async fn on_offer(self: Arc<Self>, peer: DeviceId, peer_name: String, sid: u64, id: u64, size: u64, name: String) {
        let host = self.host().clone();
        let reply = |m: Msg| {
            let host = host.clone();
            async move {
                let _ = host.send_stream(&peer, PLUGIN_ID, Some(sid), &m.encode()).await;
            }
        };
        let name = names::sanitize(&name);
        let key = Key { incoming: true, peer, id };

        if self.st.lock().expect("files lock").completed.contains(&(peer, id)) {
            return reply(Msg::Complete { id }).await;
        }

        // A re-offer for a transfer in progress: report how far we got.
        let running = self.st.lock().expect("files lock").incoming.get(&(peer, id)).map(|i| i.tx.clone());
        if let Some(tx) = running {
            let (otx, orx) = oneshot::channel();
            if tx.send(WMsg::Sync(otx)).is_ok()
                && let Ok(pos) = orx.await
            {
                self.update(key, true, |i| i.state = TransferState::Active);
                return reply(Msg::Accept { id, offset: pos }).await;
            }
            // Writer just exited; fall through and resume from the partial file.
            self.st.lock().expect("files lock").incoming.remove(&(peer, id));
        }

        let busy = self.st.lock().expect("files lock").incoming.keys().filter(|(p, _)| *p == peer).count();
        if busy >= MAX_INCOMING_PER_PEER {
            return reply(Msg::Reject { id, reason: "too many transfers at once; try again shortly".into() }).await;
        }

        let existing = self.partials.lock().expect("partials lock").get(&peer, id).filter(|p| p.size == size && p.name == name).cloned();
        let name2 = name.clone();
        let sh = self.clone();
        let opened = tokio::task::spawn_blocking(move || -> std::result::Result<(String, File, u64, Sha256), String> {
            if let Some(p) = existing {
                match sh.store.reopen(&p.token) {
                    Ok(mut f) => {
                        let len = f.metadata().map(|m| m.len()).unwrap_or(0).min(size);
                        match hash_prefix(&mut f, len) {
                            Ok(h) => return Ok((p.token, f, len, h)),
                            Err(e) => tracing::warn!("cannot resume {}: {e}", p.name),
                        }
                    }
                    Err(e) => tracing::info!("partial file for {} is gone ({e}); starting over", p.name),
                }
                sh.store.discard(&p.token);
                sh.partials.lock().expect("partials lock").remove(&peer, id);
            }
            if let Some(free) = sh.store.free_space()
                && size.saturating_add(FREE_SPACE_MARGIN) > free
            {
                return Err(format!("not enough free space ({} needed, {} free)", human(size), human(free)));
            }
            let (token, f) = sh.store.create(&name2, size).map_err(|e| format!("cannot create file: {e}"))?;
            sh.partials.lock().expect("partials lock").insert(PartialEntry {
                peer: peer.to_hex(),
                id,
                token: token.clone(),
                name: name2.clone(),
                size,
                created: unix_now(),
            });
            sh.save_partials();
            Ok((token, f, 0, Sha256::new()))
        })
        .await;
        let (token, mut file, pos, hasher) = match opened {
            Ok(Ok(v)) => v,
            Ok(Err(reason)) => {
                tracing::info!("rejecting {name} from {}: {reason}", peer.short());
                return reply(Msg::Reject { id, reason }).await;
            }
            Err(_) => return reply(Msg::Reject { id, reason: "internal error".into() }).await,
        };
        if let Err(e) = file.seek(SeekFrom::Start(pos)) {
            return reply(Msg::Reject { id, reason: format!("cannot write: {e}") }).await;
        }

        let handle = {
            let st = self.st.lock().expect("files lock");
            st.tracked.iter().find(|t| t.key == key).map(|t| t.info.id)
        }
        .unwrap_or_else(|| self.next_handle.fetch_add(1, Ordering::Relaxed));
        self.track(
            key,
            TransferInfo {
                id: handle,
                peer_id: peer.to_hex(),
                peer_name,
                incoming: true,
                file_name: name.clone(),
                size,
                transferred: pos,
                bytes_per_sec: 0,
                state: TransferState::Active,
                location: None,
                error: None,
            },
        );
        let (tx, rx) = std_mpsc::channel();
        let queued = Arc::new(AtomicU64::new(0));
        self.st.lock().expect("files lock").incoming.insert((peer, id), Incoming { tx, queued: queued.clone() });
        let w = Writer { sh: Arc::downgrade(&self), peer, id, key, token, name, size, file, hasher, pos, last_ack: pos, queued, gap_requested: false };
        if let Err(e) = std::thread::Builder::new().name("anybridge-recv".into()).spawn(move || w.run(rx)) {
            self.st.lock().expect("files lock").incoming.remove(&(peer, id));
            return reply(Msg::Reject { id, reason: format!("internal error: {e}") }).await;
        }
        tracing::info!("receiving {} ({}) from {}{}", key_name(&self, key), human(size), peer.short(), if pos > 0 { format!(", resuming at {}", human(pos)) } else { String::new() });
        reply(Msg::Accept { id, offset: pos }).await;
    }
}

fn key_name(sh: &Shared, key: Key) -> String {
    sh.st.lock().expect("files lock").tracked.iter().find(|t| t.key == key).map(|t| t.info.file_name.clone()).unwrap_or_default()
}

/// One incoming file: a dedicated thread does all disk I/O and hashing.
struct Writer {
    sh: Weak<Shared>,
    peer: DeviceId,
    id: u64,
    key: Key,
    token: String,
    name: String,
    size: u64,
    file: File,
    hasher: Sha256,
    pos: u64,
    last_ack: u64,
    queued: Arc<AtomicU64>,
    gap_requested: bool,
}

impl Writer {
    fn run(mut self, rx: std_mpsc::Receiver<WMsg>) {
        loop {
            let msg = match rx.recv_timeout(WRITER_IDLE) {
                Ok(m) => m,
                Err(_) => {
                    // Idle (sender gone for a long time) or plugin dropped: keep the partial.
                    if let Some(sh) = self.sh.upgrade() {
                        sh.st.lock().expect("files lock").incoming.remove(&(self.peer, self.id));
                    }
                    let _ = self.file.sync_data();
                    return;
                }
            };
            let Some(sh) = self.sh.upgrade() else { return };
            match msg {
                WMsg::Data(rec) => {
                    self.queued.fetch_sub(rec.len() as u64, Ordering::AcqRel);
                    let Some(Msg::Data { offset, .. }) = Msg::decode(&rec) else { continue };
                    let data = proto::data_payload(&rec);
                    if offset != self.pos {
                        // Stale data from an old session (offset < pos) or a gap (> pos):
                        // ask once to continue from where we are.
                        if offset > self.pos && !self.gap_requested {
                            self.gap_requested = true;
                            sh.send(self.peer, Msg::Accept { id: self.id, offset: self.pos });
                        }
                        continue;
                    }
                    self.gap_requested = false;
                    if self.pos + data.len() as u64 > self.size {
                        return self.fail(&sh, "the sender sent more data than announced");
                    }
                    if let Err(e) = self.file.write_all(data) {
                        return self.fail(&sh, &format!("cannot write: {e}"));
                    }
                    self.hasher.update(data);
                    self.pos += data.len() as u64;
                    if self.pos - self.last_ack >= ACK_EVERY || self.pos == self.size {
                        self.last_ack = self.pos;
                        sh.send(self.peer, Msg::Ack { id: self.id, offset: self.pos });
                        sh.progress(self.key, self.pos);
                    }
                }
                WMsg::Sync(reply) => {
                    let _ = reply.send(self.pos);
                    self.gap_requested = false;
                }
                WMsg::Done(expected) => {
                    if self.pos != self.size {
                        // Data still missing (e.g. lost in a reconnect): ask for the rest.
                        sh.send(self.peer, Msg::Accept { id: self.id, offset: self.pos });
                        continue;
                    }
                    let actual: [u8; 32] = self.hasher.clone().finalize().into();
                    if actual != expected {
                        return self.fail(&sh, "checksum mismatch; the file was discarded");
                    }
                    if let Err(e) = self.file.sync_all() {
                        return self.fail(&sh, &format!("cannot save: {e}"));
                    }
                    drop(self.file);
                    match sh.store.finish(&self.token, &self.name) {
                        Ok(location) => {
                            sh.partials.lock().expect("partials lock").remove(&self.peer, self.id);
                            sh.save_partials();
                            {
                                let mut st = sh.st.lock().expect("files lock");
                                st.incoming.remove(&(self.peer, self.id));
                                st.completed.insert((self.peer, self.id));
                            }
                            sh.send(self.peer, Msg::Complete { id: self.id });
                            tracing::info!("received {} -> {location}", self.name);
                            sh.finish(self.key, TransferState::Done, Some(location), None);
                        }
                        Err(e) => {
                            sh.store.discard(&self.token);
                            sh.partials.lock().expect("partials lock").remove(&self.peer, self.id);
                            sh.save_partials();
                            sh.st.lock().expect("files lock").incoming.remove(&(self.peer, self.id));
                            sh.send(self.peer, Msg::Failed { id: self.id, reason: format!("cannot save: {e}") });
                            sh.finish(self.key, TransferState::Failed, None, Some(format!("cannot save: {e}")));
                        }
                    }
                    return;
                }
                WMsg::Cancel => {
                    drop(self.file);
                    sh.store.discard(&self.token);
                    sh.partials.lock().expect("partials lock").remove(&self.peer, self.id);
                    sh.save_partials();
                    return;
                }
            }
        }
    }

    fn fail(self, sh: &Shared, reason: &str) {
        tracing::warn!("receiving {} failed: {reason}", self.name);
        drop(self.file);
        sh.store.discard(&self.token);
        sh.partials.lock().expect("partials lock").remove(&self.peer, self.id);
        sh.save_partials();
        sh.st.lock().expect("files lock").incoming.remove(&(self.peer, self.id));
        sh.send(self.peer, Msg::Failed { id: self.id, reason: reason.into() });
        sh.finish(self.key, TransferState::Failed, None, Some(reason.into()));
    }
}

fn hash_prefix(f: &mut File, len: u64) -> io::Result<Sha256> {
    f.seek(SeekFrom::Start(0))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut left = len;
    while left > 0 {
        let n = f.read(&mut buf[..left.min(1 << 20) as usize])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "partial file shrank"));
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(h)
}

// ------------------------------------------------------------------------------ sending

enum Outcome {
    Done,
    Failed(String),
    Cancelled(Option<String>),
}

/// Sends one device's queue, one file at a time. Exits when idle and disconnected.
async fn sender_task(sh: Weak<Shared>, peer: DeviceId, mut rx: mpsc::UnboundedReceiver<OutCmd>) {
    let mut queue: VecDeque<Job> = VecDeque::new();
    let mut session: Option<u64> = None;
    loop {
        if queue.is_empty() {
            match rx.recv().await {
                Some(OutCmd::Enqueue(j)) => queue.push_back(j),
                Some(OutCmd::Session(s)) => session = s,
                Some(OutCmd::Cancel(_) | OutCmd::Ctl(_)) => {}
                None => return,
            }
            continue;
        }
        let job = queue.pop_front().expect("non-empty");
        let Some(sh) = sh.upgrade() else { return };
        let key = Key { incoming: false, peer, id: job.id };
        let name = job.name.clone();
        let outcome = send_one(&sh, peer, &mut session, &mut rx, &mut queue, job).await;
        match outcome {
            Outcome::Done => {
                tracing::info!("sent {name} to {}", peer.short());
                sh.finish(key, TransferState::Done, None, None);
            }
            Outcome::Failed(e) => {
                tracing::warn!("sending {name} to {} failed: {e}", peer.short());
                sh.finish(key, TransferState::Failed, None, Some(e));
            }
            Outcome::Cancelled(r) => sh.finish(key, TransferState::Cancelled, None, r),
        }
    }
}

/// Sender-side reading state: file position, running hash and resume checkpoints.
struct Source {
    file: Option<File>,
    hasher: Sha256,
    read_pos: u64,
    checkpoints: Vec<(u64, Sha256)>,
}

impl Source {
    /// Position the reader at `offset` with the hash of everything before it.
    async fn rewind(&mut self, offset: u64) -> io::Result<()> {
        if offset == self.read_pos {
            return Ok(());
        }
        let (cp_pos, cp_hash) = self.checkpoints.iter().rev().find(|(p, _)| *p <= offset).cloned().unwrap_or((0, Sha256::new()));
        let mut f = self.file.take().expect("file present");
        let res = tokio::task::spawn_blocking(move || -> io::Result<(File, Sha256)> {
            f.seek(SeekFrom::Start(cp_pos))?;
            let mut h = cp_hash;
            let mut buf = vec![0u8; 1 << 20];
            let mut left = offset - cp_pos;
            while left > 0 {
                let n = f.read(&mut buf[..left.min(1 << 20) as usize])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file shrank while sending"));
                }
                h.update(&buf[..n]);
                left -= n as u64;
            }
            Ok((f, h))
        })
        .await
        .map_err(|_| io::Error::other("reader task failed"))?;
        let (f, h) = res?;
        self.file = Some(f);
        self.hasher = h;
        self.read_pos = offset;
        Ok(())
    }

    /// Read up to READ_BATCH chunks as ready-to-send data records.
    async fn read_batch(&mut self, id: u64, size: u64) -> io::Result<Vec<(u64, Vec<u8>)>> {
        let mut f = self.file.take().expect("file present");
        let mut h = std::mem::take(&mut self.hasher);
        let start = self.read_pos;
        let mut cps = Vec::new();
        let mut last_cp = self.checkpoints.last().map(|c| c.0).unwrap_or(0);
        type Batch = (File, Sha256, io::Result<Vec<(u64, Vec<u8>)>>, Vec<(u64, Sha256)>);
        let res = tokio::task::spawn_blocking(move || -> Batch {
            let mut out = Vec::with_capacity(READ_BATCH);
            let mut pos = start;
            let r = (|| {
                while out.len() < READ_BATCH && pos < size {
                    let want = (size - pos).min(CHUNK as u64) as usize;
                    let mut rec = proto::data_record(id, pos, want);
                    let hdr = rec.len();
                    rec.resize(hdr + want, 0);
                    f.read_exact(&mut rec[hdr..]).map_err(|e| {
                        if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::other("the file got shorter while sending") } else { e }
                    })?;
                    h.update(&rec[hdr..]);
                    out.push((pos, rec));
                    pos += want as u64;
                    if pos / CHECKPOINT_EVERY > last_cp / CHECKPOINT_EVERY {
                        cps.push((pos, h.clone()));
                        last_cp = pos;
                    }
                }
                Ok(())
            })();
            (f, h, r.map(|_| out), cps)
        })
        .await
        .map_err(|_| io::Error::other("reader task failed"))?;
        let (f, h, out, cps) = res;
        self.file = Some(f);
        self.hasher = h;
        let out = out?;
        if let Some((p, rec)) = out.last() {
            self.read_pos = p + proto::data_payload(rec).len() as u64;
        }
        for cp in cps {
            if self.checkpoints.last().is_none_or(|l| l.0 < cp.0) {
                self.checkpoints.push(cp);
            }
        }
        Ok(out)
    }
}

/// What to do after a wait on the command channel.
enum Wake {
    Msg(Msg),
    SessionChanged,
    Cancelled,
    Timeout,
    Closed,
}

/// Wait for a control message for transfer `id` (or a session change / cancellation).
/// Unrelated commands are handled in place: new jobs are queued, stale messages dropped.
async fn wait_cmd(
    rx: &mut mpsc::UnboundedReceiver<OutCmd>,
    queue: &mut VecDeque<Job>,
    session: &mut Option<u64>,
    sh: &Shared,
    peer: DeviceId,
    job: &Job,
    timeout: Duration,
) -> Wake {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // A zero timeout means "poll": tokio timers have 1 ms granularity, so even an
        // already-expired timeout would cost up to a millisecond per call.
        let cmd = if timeout.is_zero() {
            match rx.try_recv() {
                Ok(c) => c,
                Err(mpsc::error::TryRecvError::Empty) => return Wake::Timeout,
                Err(mpsc::error::TryRecvError::Disconnected) => return Wake::Closed,
            }
        } else {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Err(_) => return Wake::Timeout,
                Ok(None) => return Wake::Closed,
                Ok(Some(c)) => c,
            }
        };
        match cmd {
            OutCmd::Enqueue(j) => queue.push_back(j),
            OutCmd::Session(s) => {
                *session = s;
                return Wake::SessionChanged;
            }
            OutCmd::Cancel(h) if h == job.handle => return Wake::Cancelled,
            OutCmd::Cancel(h) => {
                if let Some(i) = queue.iter().position(|j| j.handle == h) {
                    let j = queue.remove(i).expect("present");
                    sh.finish(Key { incoming: false, peer, id: j.id }, TransferState::Cancelled, None, None);
                }
            }
            OutCmd::Ctl(m) => {
                let mid = match &m {
                    Msg::Accept { id, .. }
                    | Msg::Reject { id, .. }
                    | Msg::Ack { id, .. }
                    | Msg::Complete { id }
                    | Msg::Failed { id, .. }
                    | Msg::CancelByReceiver { id, .. } => *id,
                    _ => continue,
                };
                if mid == job.id {
                    return Wake::Msg(m);
                }
            }
        }
    }
}

async fn send_one(
    sh: &Arc<Shared>,
    peer: DeviceId,
    session: &mut Option<u64>,
    rx: &mut mpsc::UnboundedReceiver<OutCmd>,
    queue: &mut VecDeque<Job>,
    job: Job,
) -> Outcome {
    let host = sh.host().clone();
    let key = Key { incoming: false, peer, id: job.id };
    let id = job.id;
    let file = match job.file.try_clone() {
        Ok(f) => f,
        Err(e) => return Outcome::Failed(format!("cannot read the file: {e}")),
    };
    let mut src = Source { file: Some(file), hasher: Sha256::new(), read_pos: 0, checkpoints: vec![(0, Sha256::new())] };
    let send = |sid: u64, m: Msg| {
        let host = host.clone();
        async move { host.send_stream(&peer, PLUGIN_ID, Some(sid), &m.encode()).await }
    };
    let cancel_remote = |reason: &str| sh.send(peer, Msg::CancelBySender { id, reason: reason.into() });

    'offer: loop {
        // 1. A usable session.
        let sid = loop {
            if host.peer_name(&peer).is_none() {
                return Outcome::Failed("the device was unpaired".into());
            }
            if let Some(s) = host.session(&peer, PLUGIN_ID) {
                *session = Some(s);
                break s;
            }
            if host.is_connected(&peer) {
                return Outcome::Failed("file transfer is turned off on one of the devices".into());
            }
            sh.update(key, true, |i| {
                i.state = TransferState::Waiting;
                i.bytes_per_sec = 0;
            });
            match wait_cmd(rx, queue, session, sh, peer, &job, Duration::from_secs(10)).await {
                Wake::Cancelled => return Outcome::Cancelled(None),
                Wake::Closed => return Outcome::Cancelled(None),
                _ => continue,
            }
        };

        // 2. Offer; the answer says where to start.
        match send(sid, Msg::Offer { id, size: job.size, name: job.name.clone() }).await {
            Ok(()) => {}
            Err(Error::Unauthorized) => return Outcome::Failed("file transfer is turned off for this device".into()),
            Err(_) => continue 'offer,
        }
        let mut offset = loop {
            match wait_cmd(rx, queue, session, sh, peer, &job, OFFER_TIMEOUT).await {
                Wake::Msg(Msg::Accept { offset, .. }) => break offset,
                Wake::Msg(Msg::Reject { reason, .. }) => return Outcome::Failed(format!("declined: {reason}")),
                Wake::Msg(Msg::Complete { .. }) => return Outcome::Done,
                Wake::Msg(Msg::Failed { reason, .. }) => return Outcome::Failed(reason),
                Wake::Msg(Msg::CancelByReceiver { reason, .. }) => return Outcome::Cancelled(Some(format!("cancelled by receiver ({reason})"))),
                Wake::Msg(_) => {}
                Wake::SessionChanged | Wake::Timeout => continue 'offer,
                Wake::Cancelled => {
                    cancel_remote("cancelled");
                    return Outcome::Cancelled(None);
                }
                Wake::Closed => return Outcome::Cancelled(None),
            }
        };

        // 3. Stream from `offset` within the window.
        'stream: loop {
            if offset > job.size {
                cancel_remote("bad offset");
                return Outcome::Failed("the receiver asked for data past the end".into());
            }
            if let Err(e) = src.rewind(offset).await {
                cancel_remote("read error");
                return Outcome::Failed(format!("cannot read the file: {e}"));
            }
            sh.update(key, true, |i| {
                i.state = TransferState::Active;
                i.transferred = offset;
            });
            let mut acked = offset;
            let mut sent = offset;
            let mut pending: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
            while sent < job.size || !pending.is_empty() {
                // Drain control messages without blocking (acks arrive continuously).
                loop {
                    let wake = if sent - acked >= WINDOW {
                        wait_cmd(rx, queue, session, sh, peer, &job, STALL_TIMEOUT).await
                    } else {
                        match wait_cmd(rx, queue, session, sh, peer, &job, Duration::ZERO).await {
                            Wake::Timeout => break,
                            w => w,
                        }
                    };
                    match wake {
                        Wake::Msg(Msg::Ack { offset: a, .. }) => {
                            if a > acked && a <= sent {
                                acked = a;
                                sh.progress(key, acked);
                            }
                        }
                        Wake::Msg(Msg::Accept { offset: o, .. }) => {
                            // Receiver noticed a gap: restart from where it is.
                            offset = o;
                            continue 'stream;
                        }
                        Wake::Msg(Msg::Complete { .. }) => return Outcome::Done,
                        Wake::Msg(Msg::Failed { reason, .. }) => return Outcome::Failed(reason),
                        Wake::Msg(Msg::Reject { reason, .. }) => return Outcome::Failed(format!("declined: {reason}")),
                        Wake::Msg(Msg::CancelByReceiver { reason, .. }) => return Outcome::Cancelled(Some(format!("cancelled by receiver ({reason})"))),
                        Wake::Msg(_) => {}
                        Wake::SessionChanged | Wake::Timeout => continue 'offer,
                        Wake::Cancelled => {
                            cancel_remote("cancelled");
                            return Outcome::Cancelled(None);
                        }
                        Wake::Closed => return Outcome::Cancelled(None),
                    }
                }
                if pending.is_empty() {
                    match src.read_batch(id, job.size).await {
                        Ok(b) if b.is_empty() => break,
                        Ok(b) => pending.extend(b),
                        Err(e) => {
                            cancel_remote("read error");
                            return Outcome::Failed(format!("cannot read the file: {e}"));
                        }
                    }
                }
                let (pos, rec) = pending.pop_front().expect("non-empty");
                match host.send_stream(&peer, PLUGIN_ID, Some(sid), &rec).await {
                    Ok(()) => sent = pos + proto::data_payload(&rec).len() as u64,
                    Err(Error::Unauthorized) => return Outcome::Failed("file transfer was turned off".into()),
                    Err(_) => continue 'offer,
                }
            }

            // 4. Everything sent: check the source didn't change, then send the hash.
            let meta = job.file.metadata();
            let changed = match &meta {
                Ok(m) => m.len() != job.size || m.modified().ok() != job.modified,
                Err(_) => true,
            };
            if changed {
                cancel_remote("the file changed while sending");
                return Outcome::Failed("the file changed while it was being sent".into());
            }
            let sha256: [u8; 32] = src.hasher.clone().finalize().into();
            if send(sid, Msg::Done { id, sha256 }).await.is_err() {
                continue 'offer;
            }
            loop {
                match wait_cmd(rx, queue, session, sh, peer, &job, COMPLETE_TIMEOUT).await {
                    Wake::Msg(Msg::Complete { .. }) => return Outcome::Done,
                    Wake::Msg(Msg::Ack { offset: a, .. }) => sh.progress(key, a.min(job.size)),
                    Wake::Msg(Msg::Accept { offset: o, .. }) => {
                        offset = o;
                        continue 'stream;
                    }
                    Wake::Msg(Msg::Failed { reason, .. }) => return Outcome::Failed(reason),
                    Wake::Msg(Msg::Reject { reason, .. }) => return Outcome::Failed(format!("declined: {reason}")),
                    Wake::Msg(Msg::CancelByReceiver { reason, .. }) => return Outcome::Cancelled(Some(format!("cancelled by receiver ({reason})"))),
                    Wake::Msg(_) => {}
                    Wake::SessionChanged | Wake::Timeout => continue 'offer,
                    Wake::Cancelled => {
                        cancel_remote("cancelled");
                        return Outcome::Cancelled(None);
                    }
                    Wake::Closed => return Outcome::Cancelled(None),
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------ partials

#[derive(Serialize, Deserialize, Clone, Debug)]
struct PartialEntry {
    peer: String,
    id: u64,
    token: String,
    name: String,
    size: u64,
    created: u64,
}

#[derive(Default)]
struct Partials {
    path: Option<PathBuf>,
    entries: Vec<PartialEntry>,
}

impl Partials {
    fn load(path: PathBuf) -> Self {
        let entries = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Partials { path: Some(path), entries }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("tmp");
        let res = serde_json::to_vec(&self.entries).map_err(io::Error::other).and_then(|b| {
            std::fs::write(&tmp, b)?;
            std::fs::rename(&tmp, path)
        });
        if let Err(e) = res {
            tracing::warn!("cannot save partial-download list: {e}");
        }
    }

    fn prune(&mut self, max_age: Duration) -> Vec<PartialEntry> {
        let cutoff = unix_now().saturating_sub(max_age.as_secs());
        let (old, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.entries).into_iter().partition(|e| e.created < cutoff);
        self.entries = keep;
        old
    }

    fn get(&self, peer: &DeviceId, id: u64) -> Option<&PartialEntry> {
        let hex = peer.to_hex();
        self.entries.iter().find(|e| e.peer == hex && e.id == id)
    }

    fn insert(&mut self, e: PartialEntry) {
        self.entries.retain(|x| !(x.peer == e.peer && x.id == e.id));
        self.entries.push(e);
    }

    fn remove(&mut self, peer: &DeviceId, id: u64) -> Option<PartialEntry> {
        let hex = peer.to_hex();
        let i = self.entries.iter().position(|e| e.peer == hex && e.id == id)?;
        Some(self.entries.remove(i))
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}
