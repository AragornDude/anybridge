//! The engine: owns identity, trust store, sessions, discovery, pairing and the plugin bus.
//!
//! Locking rules: `trust` and `state` are std mutexes that are never held across an
//! `.await`, never held at the same time, and events are emitted only after they are
//! released.

use crate::beacon;
use crate::datagram::{self, OpenKey, SealKey};
use crate::ble::{self, AdvertSpec, BleAdvert};
use crate::transport::{BluetoothPlatform, BoxIo};
use crate::error::{Error, Result};
use crate::identity::{self, DeviceId, Identity, KEY_LEN};
use crate::messages::{
    ActivePlugin, Direction, Endpoints, Envelope, Hello, Manifest, Message, PairInfo, PluginCap, negotiate,
};
use crate::net::{self, LocalAddr, TransportKind};
use crate::noise;
use crate::pairing::{PAIRING_WINDOW, PairingOffer, PairingUri};
use crate::plugins::{Plugin, PluginCtx, ping};
use crate::sas::{self, PairBeacon};
use crate::session::{self, SessionEvents, SessionHandle, SessionMeta, should_replace};
use crate::storage::{SecretStore, ensure_private_dir};
use crate::trust::{Acl, Peer, TrustStore, sanitize_name};
use crate::wire::{self, PROTOCOL_VERSION};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const BEACON_SECRET_NAME: &str = "beacon.key";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CONCURRENT_HANDSHAKES: usize = 16;
const BEACON_INTERVAL: Duration = Duration::from_secs(5);
const BEACON_FRESH: Duration = Duration::from_secs(60);
const DIAL_TICK: Duration = Duration::from_secs(2);
const DIAL_MIN_BACKOFF: Duration = Duration::from_secs(1);
const DIAL_MAX_BACKOFF: Duration = Duration::from_secs(60);
const PROMOTION_INTERVAL: Duration = Duration::from_secs(30);
const MAX_ADVERTISED_ADDRS: usize = 16;
/// A BLE sighting counts as "in range" for this long.
const BT_FRESH: Duration = Duration::from_secs(30);
/// Don't let repeated BLE sightings reset dial backoff more often than this.
const BT_KICK_INTERVAL: Duration = Duration::from_secs(30);
const BT_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Bye reason used when a session is replaced by a better one.
const SUPERSEDED: &str = "superseded";
/// How long to wait for a replacement before reporting a superseded session as a disconnect.
const SUPERSEDE_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub device_name: String,
    /// TCP port to listen on (0 = ephemeral, for tests).
    pub listen_port: u16,
    pub beacon_port: u16,
    /// Send and listen for LAN presence beacons.
    pub lan_beacon: bool,
    /// Treat loopback as a LAN address. Only for running two instances on one machine.
    pub advertise_loopback: bool,
}

impl EngineConfig {
    pub fn new(data_dir: impl Into<PathBuf>, device_name: impl Into<String>) -> Self {
        EngineConfig {
            data_dir: data_dir.into(),
            device_name: device_name.into(),
            listen_port: crate::DEFAULT_LISTEN_PORT,
            beacon_port: crate::DEFAULT_BEACON_PORT,
            lan_beacon: true,
            advertise_loopback: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    PeerConnected { peer_id: String, name: String, transport: String, address: String },
    PeerDisconnected { peer_id: String, name: String },
    PairingSucceeded { peer_id: String, name: String },
    /// A pairing attempt *by another device* failed. (Our own attempts report errors directly.)
    PairingFailed { reason: String },
    PairingExpired,
    Unpaired { peer_id: String, name: String, by_remote: bool },
    PingReceived { peer_id: String, name: String, message: Option<String> },
    PluginFaulted { plugin_id: String, reason: String },
    /// A device's negotiated features changed (see `PeerInfo::features`).
    PeerUpdated { peer_id: String },
    /// The list returned by `nearby_devices()` changed.
    NearbyChanged,
    /// The nearby pairing window closed (expired, paired, cancelled or too many failures).
    NearbyEnded,
    /// Nearby pairing: show `code` and ask the user whether it matches the other screen.
    SasConfirmRequest { request_id: u64, name: String, code: String },
    /// Nearby pairing: the request is over (any outcome); dismiss its prompt.
    SasDismissed { request_id: u64 },
}

pub trait EventSink: Send + Sync {
    fn on_event(&self, event: Event);
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerInfo {
    pub peer_id: String,
    pub name: String,
    pub connected: bool,
    pub transport: Option<String>,
    pub address: Option<String>,
    pub paired_at: u64,
    /// Features usable with this device (negotiated on the last connection).
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalInfo {
    pub device_id: String,
    pub name: String,
    pub listen_port: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairingOfferInfo {
    pub uri: String,
    pub expires_in_secs: u64,
}

/// A per-device feature switch.
#[derive(Debug, Clone, Serialize)]
pub struct PluginSetting {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NearbyDevice {
    /// Opaque id for `pair_nearby` (the beacon's random offer id; changes every window).
    pub id: String,
    pub name: String,
    pub address: String,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: EngineConfig,
    identity: Identity,
    beacon_key: Zeroizing<[u8; 32]>,
    trust: Mutex<TrustStore>,
    trust_gen: AtomicU64,
    state: Mutex<State>,
    sink: Arc<dyn EventSink>,
    plugins: Vec<Arc<dyn Plugin>>,
    faulted: Mutex<HashSet<String>>,
    cancel: CancellationToken,
    dial_wake: Notify,
    local_addrs: Mutex<Vec<LocalAddr>>,
    next_id: AtomicU64,
    handshake_sem: Arc<Semaphore>,
    started: AtomicBool,
    bound_port: AtomicU16,
    bt: Mutex<Option<Arc<dyn BluetoothPlatform>>>,
    /// Local L2CAP PSM accepting connections (0 = none).
    bt_psm: AtomicU16,
    ble_wake: Notify,
    /// (bucket, trust generation, hint -> peer) for matching BLE presence adverts.
    ble_hints: Mutex<(u64, u64, HashMap<[u8; 6], DeviceId>)>,
    udp: std::sync::OnceLock<Arc<UdpSocket>>,
    dgram_keys: Mutex<HashMap<[u8; datagram::CONN_ID_LEN], RxKey>>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<DeviceId, Live>,
    offer: Option<PairingOffer>,
    pairing_busy: bool,
    dial: HashMap<DeviceId, DialState>,
    beacon_seen: HashMap<DeviceId, (SocketAddr, Instant)>,
    nearby: Option<NearbyWindow>,
    /// Keyed by the first 6 bytes of the offer id, so the same device seen over the LAN
    /// and over BLE is one entry.
    nearby_seen: HashMap<[u8; 6], NearbySeen>,
    bt_seen: HashMap<DeviceId, BtSighting>,
    /// One nearby pairing (either role) at a time.
    sas_busy: bool,
    pending_sas: HashMap<u64, oneshot::Sender<bool>>,
}

struct NearbyWindow {
    id: u64,
    offer_id: [u8; 8],
    expires: Instant,
    failures: u32,
    last_attempt: Option<Instant>,
}

struct NearbySeen {
    name: String,
    addr: Option<SocketAddr>,
    bt: Option<(String, u16)>,
    seen: Instant,
}

struct BtSighting {
    address: String,
    psm: u16,
    seen: Instant,
}

/// Where to dial.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Target {
    Tcp(SocketAddr),
    Bt { address: String, psm: u16 },
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Tcp(a) => write!(f, "{a}"),
            Target::Bt { address, .. } => write!(f, "bt:{address}"),
        }
    }
}

/// Runs a closure on the state when dropped (resets "busy" flags on every exit path).
struct StateGuard<'a, F: Fn(&mut State)>(&'a Mutex<State>, F);

impl<F: Fn(&mut State)> Drop for StateGuard<'_, F> {
    fn drop(&mut self) {
        if let Ok(mut st) = self.0.lock() {
            (self.1)(&mut st);
        }
    }
}

struct Live {
    handle: SessionHandle,
    ready: bool,
    active: BTreeMap<String, ActivePlugin>,
    seq: u64,
    /// UDP path to the peer, once it has offered a datagram key.
    dgram_tx: Option<(SealKey, SocketAddr)>,
    /// What the peer last advertised (to renegotiate when our per-device switches change).
    remote_manifest: Manifest,
}

/// A datagram receive key we offered on session `session_id`.
struct RxKey {
    peer: DeviceId,
    session_id: u64,
    key: OpenKey,
}

struct DialState {
    next_at: Instant,
    delay: Duration,
    in_progress: bool,
    promo_next_at: Instant,
    last_bt_kick: Option<Instant>,
}

impl DialState {
    fn new() -> Self {
        let now = Instant::now();
        DialState { next_at: now, delay: DIAL_MIN_BACKOFF, in_progress: false, promo_next_at: now, last_bt_kick: None }
    }
    fn reset(&mut self) {
        let now = Instant::now();
        self.next_at = now;
        self.delay = DIAL_MIN_BACKOFF;
        self.promo_next_at = now;
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What a plugin may do with the engine. Holds only a weak reference.
#[derive(Clone)]
pub struct PluginHost {
    inner: Weak<Inner>,
}

impl PluginHost {
    fn inner(&self) -> Result<Arc<Inner>> {
        self.inner.upgrade().ok_or_else(|| Error::NotFound("engine stopped".into()))
    }

    /// The current ready session to `peer` on which `plugin_id` may send, if any.
    pub fn session(&self, peer: &DeviceId, plugin_id: &str) -> Option<u64> {
        let inner = self.inner().ok()?;
        let st = inner.state.lock().expect("state lock");
        st.sessions
            .get(peer)
            .filter(|l| l.ready && !l.handle.is_closed())
            .filter(|l| l.active.get(plugin_id).is_some_and(|a| a.can_send))
            .map(|l| l.handle.meta.id)
    }

    /// Whether a ready session to `peer` exists (regardless of features).
    pub fn is_connected(&self, peer: &DeviceId) -> bool {
        let Ok(inner) = self.inner() else { return false };
        let st = inner.state.lock().expect("state lock");
        st.sessions.get(peer).is_some_and(|l| l.ready && !l.handle.is_closed())
    }

    /// Send one record on `plugin_id`'s stream channel, waiting while the link is busy.
    /// With `session_id`, fails instead of using a different (newer) session.
    /// Errors: `Unauthorized` if the feature is off on either side, `NotFound` if there is
    /// no (matching) session.
    pub async fn send_stream(&self, peer: &DeviceId, plugin_id: &str, session_id: Option<u64>, payload: &[u8]) -> Result<()> {
        if payload.len() > wire::MAX_STREAM_PAYLOAD {
            return Err(Error::Invalid("stream payload too large".into()));
        }
        let inner = self.inner()?;
        let plugin = inner.plugin(plugin_id).ok_or_else(|| Error::NotFound(format!("plugin {plugin_id} unavailable")))?;
        let channel = plugin.stream_channel().ok_or_else(|| Error::Invalid(format!("{plugin_id} has no stream channel")))?;
        if !inner.acl_for(peer, plugin.as_ref()).allow_send {
            return Err(Error::Unauthorized);
        }
        let handle = {
            let st = inner.state.lock().expect("state lock");
            let l = st
                .sessions
                .get(peer)
                .filter(|l| l.ready && !l.handle.is_closed())
                .filter(|l| session_id.is_none_or(|id| id == l.handle.meta.id))
                .ok_or_else(|| Error::NotFound("device is not connected".into()))?;
            if !l.active.get(plugin_id).is_some_and(|a| a.can_send) {
                return Err(Error::Unauthorized);
            }
            l.handle.clone()
        };
        drop(inner);
        let mut body = Vec::with_capacity(payload.len() + 1);
        body.push(channel);
        body.extend_from_slice(payload);
        handle.send_stream(body).await.map_err(|_| Error::NotFound("connection lost".into()))
    }

    pub fn peer_name(&self, peer: &DeviceId) -> Option<String> {
        let inner = self.inner().ok()?;
        let t = inner.trust.lock().expect("trust lock");
        t.get(peer).map(|p| p.name.clone())
    }

    pub fn data_dir(&self) -> Option<PathBuf> {
        Some(self.inner().ok()?.cfg.data_dir.clone())
    }
}

impl Engine {
    pub fn new(cfg: EngineConfig, secrets: Arc<dyn SecretStore>, sink: Arc<dyn EventSink>) -> Result<Self> {
        Self::with_plugins(cfg, secrets, sink, Vec::new())
    }

    /// Like `new`, plus host-provided plugins (e.g. the Android audio player).
    pub fn with_plugins(
        cfg: EngineConfig,
        secrets: Arc<dyn SecretStore>,
        sink: Arc<dyn EventSink>,
        extra: Vec<Arc<dyn Plugin>>,
    ) -> Result<Self> {
        ensure_private_dir(&cfg.data_dir)?;
        let identity = Identity::load_or_create(secrets.as_ref())?;
        let beacon_key = identity::load_or_create_secret32(secrets.as_ref(), BEACON_SECRET_NAME)?;
        let trust = TrustStore::load(cfg.data_dir.join("trust.json"))?;
        let mut plugins: Vec<Arc<dyn Plugin>> = vec![Arc::new(ping::PingPlugin::default())];
        for p in extra {
            if plugins.iter().any(|q| q.id() == p.id()) {
                return Err(Error::Invalid(format!("plugin {} registered twice", p.id())));
            }
            plugins.push(p);
        }
        tracing::info!("device id {}", identity.id());
        let engine = Engine {
            inner: Arc::new(Inner {
                bound_port: AtomicU16::new(cfg.listen_port),
                cfg,
                identity,
                beacon_key,
                trust: Mutex::new(trust),
                trust_gen: AtomicU64::new(0),
                state: Mutex::new(State::default()),
                sink,
                plugins,
                faulted: Mutex::new(HashSet::new()),
                cancel: CancellationToken::new(),
                dial_wake: Notify::new(),
                local_addrs: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(1),
                handshake_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)),
                started: AtomicBool::new(false),
                bt: Mutex::new(None),
                bt_psm: AtomicU16::new(0),
                ble_wake: Notify::new(),
                ble_hints: Mutex::new((u64::MAX, u64::MAX, HashMap::new())),
                udp: std::sync::OnceLock::new(),
                dgram_keys: Mutex::new(HashMap::new()),
            }),
        };
        for p in &engine.inner.plugins {
            p.attach(PluginHost { inner: Arc::downgrade(&engine.inner) });
        }
        Ok(engine)
    }

    /// Bind sockets and start background tasks. Must be called inside a tokio runtime.
    pub async fn start(&self) -> Result<()> {
        let inner = &self.inner;
        if inner.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let listener = bind_listener(inner.cfg.listen_port).await?;
        let port = listener.local_addr()?.port();
        inner.bound_port.store(port, Ordering::SeqCst);
        tracing::info!("listening on tcp port {port}");
        match bind_udp(port) {
            Ok(sock) => {
                let sock = Arc::new(sock);
                let _ = inner.udp.set(sock.clone());
                tokio::spawn(inner.clone().run_udp_rx(sock));
            }
            Err(e) => tracing::warn!("real-time datagrams over UDP disabled: {e}"),
        }

        tokio::spawn(inner.clone().run_listener(listener));
        tokio::spawn(inner.clone().run_dialer());
        tokio::spawn(inner.clone().run_ble_advertiser());
        // The receive socket serves both presence beacons and nearby-pairing beacons.
        match bind_beacon_rx(inner.cfg.beacon_port) {
            Ok(sock) => {
                tokio::spawn(inner.clone().run_beacon_rx(sock));
            }
            Err(e) => tracing::warn!("LAN discovery disabled: cannot bind udp {}: {e}", inner.cfg.beacon_port),
        }
        if inner.cfg.lan_beacon {
            tokio::spawn(inner.clone().run_beacon_tx());
        }
        Ok(())
    }

    pub fn stop(&self) {
        self.inner.cancel.cancel();
    }

    pub fn local_info(&self) -> LocalInfo {
        LocalInfo {
            device_id: self.inner.identity.id().to_hex(),
            name: self.inner.cfg.device_name.clone(),
            listen_port: self.inner.bound_port.load(Ordering::SeqCst),
        }
    }

    pub fn device_id(&self) -> DeviceId {
        self.inner.identity.id()
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        let peers: Vec<(DeviceId, String, u64, Vec<String>)> = {
            let t = self.inner.trust.lock().expect("trust lock");
            t.all().map(|p| (p.id, p.name.clone(), p.paired_at, p.features.clone())).collect()
        };
        let st = self.inner.state.lock().expect("state lock");
        let mut out: Vec<PeerInfo> = peers
            .into_iter()
            .map(|(id, name, paired_at, features)| {
                let live = st.sessions.get(&id).filter(|l| l.ready && !l.handle.is_closed());
                PeerInfo {
                    peer_id: id.to_hex(),
                    name,
                    connected: live.is_some(),
                    transport: live.map(|l| l.handle.meta.kind.as_str().to_string()),
                    address: live.map(|l| l.handle.meta.remote.clone()),
                    paired_at,
                    features,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.peer_id.cmp(&b.peer_id)));
        out
    }

    /// Replace the set of local interface addresses (hosts call this on network changes).
    pub fn set_local_addrs(&self, mut addrs: Vec<LocalAddr>) {
        for a in &mut addrs {
            a.ip = net::canonical(a.ip);
        }
        addrs.sort_by_key(|a| (a.ip, a.prefix));
        addrs.dedup();
        let changed = {
            let mut cur = self.inner.local_addrs.lock().expect("addr lock");
            if *cur != addrs {
                *cur = addrs;
                true
            } else {
                false
            }
        };
        if changed {
            tracing::info!("local addresses changed");
            let current: HashSet<IpAddr> = self.inner.local_addrs.lock().expect("addr lock").iter().map(|a| a.ip).collect();
            let update = Message::EndpointsUpdate { endpoints: self.inner.endpoints() };
            for l in self.inner.state.lock().expect("state lock").sessions.values() {
                match l.handle.meta.local_ip {
                    // The interface this TCP session ran over is gone (Wi-Fi dropped): the
                    // session is dead even if no timeout has fired yet. Close it now so a
                    // fallback path (Tailscale, Bluetooth) is dialed immediately.
                    Some(ip) if !current.contains(&ip) => {
                        tracing::info!("closing session to {} on vanished address {ip}", l.handle.meta.peer.short());
                        l.handle.close("network changed");
                    }
                    _ if l.ready => {
                        l.handle.try_send(update.clone());
                    }
                    _ => {}
                }
            }
            self.network_changed();
        }
    }

    /// Reset backoff and redial everything now (network change, resume from sleep...).
    pub fn network_changed(&self) {
        {
            let mut st = self.inner.state.lock().expect("state lock");
            for ds in st.dial.values_mut() {
                ds.reset();
            }
            st.beacon_seen.clear();
        }
        self.inner.dial_wake.notify_one();
    }

    /// Open a 120 s pairing window and return the link to show as a QR code.
    pub fn start_pairing(&self) -> Result<PairingOfferInfo> {
        let inner = &self.inner;
        if !inner.started.load(Ordering::SeqCst) {
            return Err(Error::NotRunning);
        }
        let port = inner.bound_port.load(Ordering::SeqCst);
        let addrs: Vec<SocketAddr> =
            inner.advertised_ips().into_iter().map(|ip| SocketAddr::new(ip, port)).take(8).collect();
        if addrs.is_empty() {
            return Err(Error::Invalid("no usable network address to pair over".into()));
        }
        let mut token = Zeroizing::new([0u8; 32]);
        rand::fill(&mut token[..]);
        let id = inner.next_id.fetch_add(1, Ordering::SeqCst);
        let uri = PairingUri { public_key: *inner.identity.public_key(), token: *token, addrs }.encode();
        {
            let mut st = inner.state.lock().expect("state lock");
            st.offer = Some(PairingOffer { id, token, expires: Instant::now() + PAIRING_WINDOW });
        }
        let weak = Arc::downgrade(inner);
        tokio::spawn(async move {
            tokio::time::sleep(PAIRING_WINDOW).await;
            let Some(inner) = weak.upgrade() else { return };
            let expired = {
                let mut st = inner.state.lock().expect("state lock");
                if st.offer.as_ref().is_some_and(|o| o.id == id) {
                    st.offer = None;
                    true
                } else {
                    false
                }
            };
            if expired {
                inner.sink.on_event(Event::PairingExpired);
            }
        });
        Ok(PairingOfferInfo { uri, expires_in_secs: PAIRING_WINDOW.as_secs() })
    }

    pub fn cancel_pairing(&self) {
        self.inner.state.lock().expect("state lock").offer = None;
    }

    /// Pair with the device whose QR code / link we scanned.
    pub async fn join_pairing(&self, uri: &str) -> Result<PeerInfo> {
        let inner = &self.inner;
        let u = PairingUri::parse(uri)?;
        let peer_id = DeviceId::from_public_key(&u.public_key);
        if peer_id == inner.identity.id() {
            return Err(Error::Invalid("that pairing code belongs to this device".into()));
        }
        let mut addrs = u.addrs.clone();
        let local = inner.local_addrs.lock().expect("addr lock").clone();
        // Prefer addresses on our own subnets, then Tailscale, then anything else.
        addrs.sort_by_key(|a| {
            if local.iter().any(|l| !net::is_tailscale(&l.ip) && net::same_subnet(l, &a.ip())) {
                0
            } else if net::is_tailscale(&a.ip()) {
                1
            } else {
                2
            }
        });
        let mut last_err = Error::Invalid("no address in the pairing link was reachable".into());
        for addr in addrs {
            let res = async {
                let s = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => return Err(Error::Pairing(format!("cannot connect to {addr}: {e}"))),
                    Err(_) => {
                        return Err(Error::Pairing(format!(
                            "cannot connect to {addr}: no response (firewall, different network, or missing local-network permission?)"
                        )));
                    }
                };
                s.set_nodelay(true).ok();
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, inner.pair_as_initiator(Box::new(s), &u)).await {
                    Ok(Ok(name)) => Ok(name),
                    Ok(Err(e)) => Err(Error::Pairing(format!("pairing with {addr} failed: {e}"))),
                    Err(_) => Err(Error::Pairing(format!("pairing with {addr} timed out (is the pairing code still valid?)"))),
                }
            }
            .await;
            match res {
                Ok(name) => {
                    inner.after_paired(peer_id, &name);
                    return Ok(PeerInfo {
                        peer_id: peer_id.to_hex(),
                        name,
                        connected: false,
                        transport: None,
                        address: None,
                        paired_at: unix_now(),
                        features: Vec::new(),
                    });
                }
                Err(e) => {
                    tracing::info!("pairing via {addr} failed: {e}");
                    last_err = e;
                }
            }
        }
        // The caller gets the error directly; PairingFailed events are for the responder side.
        Err(last_err)
    }

    /// Open the 120 s nearby-pairing window: advertise this device on the LAN and collect
    /// other devices that are also in the pairing menu. Calling again extends the window.
    pub fn start_nearby(&self) -> Result<u64> {
        let inner = &self.inner;
        if !inner.started.load(Ordering::SeqCst) {
            return Err(Error::NotRunning);
        }
        let id = inner.next_id.fetch_add(1, Ordering::SeqCst);
        let mut offer_id = [0u8; 8];
        rand::fill(&mut offer_id);
        {
            let mut st = inner.state.lock().expect("state lock");
            st.nearby = Some(NearbyWindow {
                id,
                offer_id,
                expires: Instant::now() + sas::NEARBY_WINDOW,
                failures: 0,
                last_attempt: None,
            });
            st.nearby_seen.clear();
        }
        tokio::spawn(inner.clone().run_nearby(id));
        inner.ble_wake.notify_one();
        Ok(sas::NEARBY_WINDOW.as_secs())
    }

    pub fn stop_nearby(&self) {
        self.inner.end_nearby(None);
    }

    /// Devices currently advertising nearby pairing (only while our own window is open).
    pub fn nearby_devices(&self) -> Vec<NearbyDevice> {
        let st = self.inner.state.lock().expect("state lock");
        if st.nearby.is_none() {
            return Vec::new();
        }
        let mut v: Vec<NearbyDevice> = st
            .nearby_seen
            .iter()
            .filter(|(_, s)| s.seen.elapsed() < sas::NEARBY_STALE)
            .map(|(id, s)| NearbyDevice {
                id: hex::encode(id),
                name: s.name.clone(),
                address: match (&s.addr, &s.bt) {
                    (Some(a), _) => a.to_string(),
                    (None, Some((b, _))) => format!("Bluetooth {b}"),
                    (None, None) => String::new(),
                },
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        v
    }

    /// Pair with a device from `nearby_devices()`. Emits `SasConfirmRequest`; completes when
    /// both users have confirmed the code (or fails if either rejects or time runs out).
    pub async fn pair_nearby(&self, id: &str) -> Result<PeerInfo> {
        let inner = &self.inner;
        let offer: [u8; 6] = hex::decode(id.trim())
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| Error::Invalid("bad nearby device id".into()))?;
        let (target, window_id) = {
            let mut st = inner.state.lock().expect("state lock");
            let window_id = st
                .nearby
                .as_ref()
                .filter(|w| Instant::now() < w.expires)
                .map(|w| w.id)
                .ok_or_else(|| Error::Invalid("open the pairing menu first".into()))?;
            let seen = st
                .nearby_seen
                .get(&offer)
                .filter(|s| s.seen.elapsed() < sas::NEARBY_STALE * 2)
                .ok_or_else(|| Error::NotFound("that device is no longer nearby".into()))?;
            // Prefer Wi-Fi; fall back to Bluetooth.
            let target = match (&seen.addr, &seen.bt) {
                (Some(a), _) => Target::Tcp(*a),
                (None, Some((address, psm))) if *psm != 0 => Target::Bt { address: address.clone(), psm: *psm },
                _ => return Err(Error::NotFound("that device cannot accept connections right now".into())),
            };
            if st.sas_busy {
                return Err(Error::Invalid("another pairing is already in progress".into()));
            }
            st.sas_busy = true;
            (target, window_id)
        };
        let _busy = StateGuard(&inner.state, |st: &mut State| st.sas_busy = false);
        let addr = target.to_string();

        let res: Result<(DeviceId, String)> = async {
            let (mut s, _) = inner
                .connect_target(&target)
                .await
                .map_err(|e| Error::Pairing(format!("cannot connect to {addr}: {e}")))?;
            let xx = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::initiate_xx(&mut s, &inner.identity)).await??;
            let peer = DeviceId::from_public_key(&xx.remote_static);
            if peer == inner.identity.id() {
                return Err(Error::protocol("that is this device"));
            }
            let (mut r, mut w) = noise::split(s, xx.transport);
            inner.sas_flow(&mut r, &mut w, true, &xx.handshake_hash).await?;
            let name = tokio::time::timeout(HANDSHAKE_TIMEOUT, inner.finish_pair_initiator(&mut r, &mut w, xx.remote_static))
                .await??;
            Ok((peer, name))
        }
        .await;

        match res {
            Ok((peer, name)) => {
                inner.after_paired(peer, &name);
                inner.end_nearby(Some(window_id));
                Ok(PeerInfo {
                    peer_id: peer.to_hex(),
                    name,
                    connected: false,
                    transport: None,
                    address: None,
                    paired_at: unix_now(),
                    features: Vec::new(),
                })
            }
            Err(e) => {
                tracing::info!("nearby pairing with {addr} failed: {e}");
                Err(e)
            }
        }
    }

    /// Answer a `SasConfirmRequest`: `accept` only if the codes on both screens match.
    pub fn confirm_sas(&self, request_id: u64, accept: bool) -> Result<()> {
        let tx = self.inner.state.lock().expect("state lock").pending_sas.remove(&request_id);
        match tx {
            Some(tx) => {
                let _ = tx.send(accept);
                Ok(())
            }
            None => Err(Error::NotFound("no such pairing request (it may have expired)".into())),
        }
    }

    /// Attach (or detach) the host's Bluetooth implementation.
    pub fn set_bluetooth(&self, platform: Option<Arc<dyn BluetoothPlatform>>) {
        let detached = platform.is_none();
        *self.inner.bt.lock().expect("bt lock") = platform;
        if detached {
            self.inner.bt_psm.store(0, Ordering::SeqCst);
            self.inner.state.lock().expect("state lock").bt_seen.clear();
        }
        self.inner.ble_wake.notify_one();
    }

    /// The L2CAP PSM we accept connections on (`None` = not listening).
    pub fn set_bluetooth_psm(&self, psm: Option<u16>) {
        self.inner.bt_psm.store(psm.unwrap_or(0), Ordering::SeqCst);
        self.inner.ble_wake.notify_one();
    }

    /// A BLE advertisement with our service data was seen. `name` is the advertised local
    /// name, if any (only meaningful for pairing adverts).
    pub fn bluetooth_advert_seen(&self, address: &str, service_data: &[u8], name: Option<&str>) {
        let Some(adv) = BleAdvert::decode(service_data) else { return };
        match adv {
            BleAdvert::Presence { hint, psm } => self.inner.on_ble_presence(address, hint, psm),
            BleAdvert::Pairing { offer, psm } => self.inner.on_ble_pairing(address, offer, psm, name),
        }
    }

    /// An inbound L2CAP connection was accepted by the host.
    pub fn bluetooth_incoming(&self, stream: BoxIo, address: &str) {
        let inner = self.inner.clone();
        let address = format!("bt:{address}");
        let Ok(permit) = inner.handshake_sem.clone().try_acquire_owned() else {
            tracing::warn!("too many concurrent handshakes, dropping {address}");
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = inner.handle_stream(stream, address.clone(), TransportKind::Bluetooth, None).await {
                tracing::debug!("inbound Bluetooth connection from {address} rejected: {e}");
            }
        });
    }

    /// This device's feature switches for a paired device.
    pub fn plugin_settings(&self, peer_id: &str) -> Result<Vec<PluginSetting>> {
        let peer = DeviceId::from_hex(peer_id)?;
        if !self.inner.trust.lock().expect("trust lock").contains(&peer) {
            return Err(Error::NotFound("no such paired device".into()));
        }
        Ok(self
            .inner
            .plugins
            .iter()
            .map(|p| {
                let acl = self.inner.acl_for(&peer, p.as_ref());
                let enabled = (p.direction().can_send() && acl.allow_send) || (p.direction().can_receive() && acl.allow_receive);
                PluginSetting { id: p.id().to_string(), enabled }
            })
            .collect())
    }

    /// Turn a feature on or off for one paired device. Takes effect immediately on a live
    /// connection: the device is told the feature is no longer (or again) offered.
    pub fn set_plugin_enabled(&self, peer_id: &str, plugin_id: &str, enabled: bool) -> Result<()> {
        let inner = &self.inner;
        let peer = DeviceId::from_hex(peer_id)?;
        if !inner.plugins.iter().any(|p| p.id() == plugin_id) {
            return Err(Error::NotFound(format!("unknown feature {plugin_id}")));
        }
        inner
            .trust
            .lock()
            .expect("trust lock")
            .set_acl(&peer, plugin_id, Acl { allow_send: enabled, allow_receive: enabled })?;
        tracing::info!("{plugin_id} {} for {}", if enabled { "enabled" } else { "disabled" }, peer.short());
        let manifest = inner.manifest_for(&peer);
        // Also before `ready`: our hello may already be on the wire with the old offer, and the
        // update (ordered after it) is the only way the peer learns about the change.
        if let Some(l) = inner.state.lock().expect("state lock").sessions.get(&peer) {
            l.handle.try_send(Message::ManifestUpdate { manifest });
        }
        inner.renegotiate(&peer, None, None);
        Ok(())
    }

    /// Best-effort real-time send on `plugin_id`'s datagram channel. Never blocks or queues
    /// more than a few frames: returns `Ok(false)` if the datagram was dropped.
    pub fn send_datagram(&self, peer: &DeviceId, plugin_id: &str, payload: &[u8]) -> Result<bool> {
        self.inner.send_datagram(peer, plugin_id, payload)
    }

    /// Send a plugin message (reliable, ordered) to a connected peer.
    pub async fn send_message(&self, peer: &DeviceId, plugin_id: &str, msg_type: &str, payload: Vec<u8>) -> Result<()> {
        self.inner.send_envelope(*peer, plugin_id, msg_type, payload).await
    }

    /// Send a `core.ping` to a connected peer; it shows up as a notification there.
    pub async fn send_ping(&self, peer_id: &str, message: Option<&str>) -> Result<()> {
        let peer = DeviceId::from_hex(peer_id)?;
        let payload = ping::encode(message)?;
        self.inner.send_envelope(peer, ping::ID, ping::MSG_PING, payload).await
    }

    /// Forget a peer. If it is connected it is told to forget us too.
    pub async fn unpair(&self, peer_id: &str) -> Result<()> {
        let inner = &self.inner;
        let peer = DeviceId::from_hex(peer_id)?;
        let live = {
            let mut st = inner.state.lock().expect("state lock");
            st.dial.remove(&peer);
            st.beacon_seen.remove(&peer);
            st.sessions.remove(&peer)
        };
        if let Some(live) = live {
            let _ = live.handle.send(Message::Unpair {}).await;
            live.handle.close("unpaired");
        }
        let removed = inner.trust.lock().expect("trust lock").remove(&peer)?;
        inner.trust_gen.fetch_add(1, Ordering::SeqCst);
        let Some(p) = removed else { return Err(Error::NotFound(format!("peer {peer_id}"))) };
        inner.sink.on_event(Event::Unpaired { peer_id: peer.to_hex(), name: p.name, by_remote: false });
        Ok(())
    }
}

async fn bind_listener(port: u16) -> Result<TcpListener> {
    // Dual-stack first; fall back to IPv4-only.
    let v6 = (|| -> std::io::Result<std::net::TcpListener> {
        let s = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
        s.set_only_v6(false)?;
        s.set_reuse_address(true)?;
        s.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port).into())?;
        s.listen(128)?;
        s.set_nonblocking(true)?;
        Ok(s.into())
    })();
    let std_listener = match v6 {
        Ok(l) => l,
        Err(e) => {
            tracing::debug!("dual-stack bind failed ({e}), using IPv4");
            let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
            s.set_reuse_address(true)?;
            s.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port).into())?;
            s.listen(128)?;
            s.set_nonblocking(true)?;
            s.into()
        }
    };
    Ok(TcpListener::from_std(std_listener)?)
}

fn bind_beacon_rx(port: u16) -> std::io::Result<UdpSocket> {
    let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port).into())?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

fn bind_udp(port: u16) -> std::io::Result<UdpSocket> {
    let v6 = (|| -> std::io::Result<std::net::UdpSocket> {
        let s = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        s.set_only_v6(false)?;
        s.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port).into())?;
        s.set_nonblocking(true)?;
        Ok(s.into())
    })();
    let std_sock = match v6 {
        Ok(s) => s,
        Err(_) => {
            let s = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))?;
            s.set_nonblocking(true)?;
            s
        }
    };
    UdpSocket::from_std(std_sock)
}

fn make_broadcast_socket() -> std::io::Result<UdpSocket> {
    let s = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s)
}

/// Weak back-reference handed to session tasks so sessions never keep the engine alive.
struct Hooks(Weak<Inner>);

impl SessionEvents for Hooks {
    fn on_stream(&self, meta: &SessionMeta, body: Vec<u8>) {
        if let Some(inner) = self.0.upgrade()
            && !body.is_empty()
        {
            inner.deliver_stream(meta, body);
        }
    }
    fn on_message(&self, meta: &SessionMeta, msg: Message) {
        if let Some(inner) = self.0.upgrade() {
            inner.on_message(meta, msg);
        }
    }
    fn on_closed(&self, meta: &SessionMeta, peer_reason: Option<&str>) {
        if let Some(inner) = self.0.upgrade() {
            inner.on_closed(meta, peer_reason);
        }
    }
    fn on_datagram(&self, meta: &SessionMeta, body: Vec<u8>) {
        if let Some(inner) = self.0.upgrade()
            && let Some((&channel, payload)) = body.split_first()
        {
            inner.deliver_datagram(meta.peer, Some(meta.id), channel, payload);
        }
    }
}

impl Inner {
    fn addr_ok(&self, ip: &IpAddr) -> bool {
        net::is_usable(ip) || (self.cfg.advertise_loopback && ip.is_loopback())
    }

    /// Our addresses as advertised to peers: LAN first, then Tailscale.
    fn advertised_ips(&self) -> Vec<IpAddr> {
        let mut ips: Vec<IpAddr> = self
            .local_addrs
            .lock()
            .expect("addr lock")
            .iter()
            .map(|a| a.ip)
            .filter(|ip| self.addr_ok(ip))
            .collect();
        ips.sort_by_key(|ip| (net::is_tailscale(ip), ip.is_ipv6()));
        ips.truncate(MAX_ADVERTISED_ADDRS);
        ips
    }

    fn endpoints(&self) -> Endpoints {
        Endpoints { port: self.bound_port.load(Ordering::SeqCst), addrs: self.advertised_ips() }
    }

    /// What we offer to `peer`: every healthy plugin, restricted to the directions this
    /// device's per-device switches (ACLs) allow. A switched-off feature is simply not
    /// offered, so the peer sees it as unsupported (e.g. its audio output disappears).
    fn manifest_for(&self, peer: &DeviceId) -> Manifest {
        let faulted = self.faulted.lock().expect("faulted lock").clone();
        let mut plugins = BTreeMap::new();
        for p in self.plugins.iter().filter(|p| !faulted.contains(p.id())) {
            let acl = self.acl_for(peer, p.as_ref());
            let send = p.direction().can_send() && acl.allow_send;
            let recv = p.direction().can_receive() && acl.allow_receive;
            let direction = match (send, recv) {
                (true, true) => Direction::Both,
                (true, false) => Direction::SendOnly,
                (false, true) => Direction::ReceiveOnly,
                (false, false) => continue,
            };
            plugins.insert(p.id().to_string(), PluginCap { versions: p.versions().to_vec(), direction });
        }
        Manifest { plugins }
    }

    fn hello(&self, peer: &DeviceId) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            name: self.cfg.device_name.clone(),
            manifest: self.manifest_for(peer),
            endpoints: self.endpoints(),
        }
    }

    /// Recompute what is usable with `peer` after either side's offer changed, persist it and
    /// tell the host.
    fn renegotiate(&self, peer: &DeviceId, session_id: Option<u64>, remote: Option<Manifest>) {
        let local = self.manifest_for(peer);
        let active = {
            let mut st = self.state.lock().expect("state lock");
            let Some(l) = st.sessions.get_mut(peer).filter(|l| session_id.is_none_or(|id| l.handle.meta.id == id)) else {
                return;
            };
            if let Some(m) = remote {
                l.remote_manifest = m;
            }
            l.active = negotiate(&local, &l.remote_manifest);
            l.active.keys().cloned().collect::<Vec<_>>()
        };
        if let Err(e) = self.trust.lock().expect("trust lock").update_features(peer, active) {
            tracing::warn!("could not persist peer features: {e}");
        }
        self.sink.on_event(Event::PeerUpdated { peer_id: peer.to_hex() });
    }

    fn pair_info(&self) -> PairInfo {
        PairInfo { name: self.cfg.device_name.clone(), beacon_key: self.beacon_key.to_vec(), endpoints: self.endpoints() }
    }

    fn sanitize_endpoints(&self, e: &Endpoints) -> Endpoints {
        Endpoints {
            port: e.port,
            addrs: e
                .addrs
                .iter()
                .map(|ip| net::canonical(*ip))
                .filter(|ip| self.addr_ok(ip))
                .take(MAX_ADVERTISED_ADDRS)
                .collect(),
        }
    }

    fn acl_for(&self, peer: &DeviceId, plugin: &dyn Plugin) -> Acl {
        let t = self.trust.lock().expect("trust lock");
        t.get(peer).and_then(|p| p.plugin_acls.get(plugin.id()).copied()).unwrap_or_else(|| plugin.default_acl())
    }

    // ---------------------------------------------------------------- sessions

    /// Install a freshly authenticated connection as the session for its peer, or reject it
    /// in favour of the existing one. Returns whether it was installed.
    fn install<R, W>(self: &Arc<Self>, meta: SessionMeta, reader: noise::ChannelReader<R>, mut writer: noise::ChannelWriter<W>) -> bool
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let local = self.identity.id();
        let hooks: Arc<dyn SessionEvents> = Arc::new(Hooks(Arc::downgrade(self)));
        let (handle, old) = {
            let mut st = self.state.lock().expect("state lock");
            if let Some(existing) = st.sessions.get(&meta.peer)
                && !should_replace(&existing.handle.meta, existing.handle.is_closed(), &meta, local, Instant::now())
            {
                drop(st);
                tracing::debug!("rejecting duplicate session to {}", meta.peer.short());
                tokio::spawn(async move {
                    let _ = session::send_message(&mut writer, &Message::Bye { reason: "duplicate".into() }).await;
                    writer.shutdown().await;
                });
                return false;
            }
            let handle = session::spawn(meta.clone(), reader, writer, hooks, &self.cancel);
            let old = st.sessions.insert(
                meta.peer,
                Live { handle: handle.clone(), ready: false, active: BTreeMap::new(), seq: 0, dgram_tx: None, remote_manifest: Manifest::default() },
            );
            st.dial.entry(meta.peer).or_insert_with(DialState::new).reset();
            (handle, old)
        };
        if let Some(old) = old {
            tracing::info!(
                "session to {} replaced ({} -> {})",
                meta.peer.short(),
                old.handle.meta.kind.as_str(),
                meta.kind.as_str()
            );
            old.handle.close(SUPERSEDED);
        }
        handle.try_send(Message::Hello(self.hello(&meta.peer)));
        true
    }

    fn on_message(self: &Arc<Self>, meta: &SessionMeta, msg: Message) {
        match msg {
            Message::Hello(h) => self.on_hello(meta, h),
            Message::ManifestUpdate { manifest } => self.renegotiate(&meta.peer, Some(meta.id), Some(manifest)),
            Message::Envelope(env) => self.on_envelope(meta, env),
            Message::DatagramOffer { conn_id, key, udp_port } => self.on_datagram_offer(meta, conn_id, key, udp_port),
            Message::EndpointsUpdate { endpoints } => {
                let endpoints = self.sanitize_endpoints(&endpoints);
                if let Err(e) = self.trust.lock().expect("trust lock").update_endpoints(&meta.peer, &endpoints) {
                    tracing::warn!("could not persist peer endpoints: {e}");
                }
                // A better path may now exist (e.g. Bluetooth -> Wi-Fi): look now.
                if let Some(ds) = self.state.lock().expect("state lock").dial.get_mut(&meta.peer) {
                    ds.promo_next_at = Instant::now();
                }
                self.dial_wake.notify_one();
            }
            Message::Unpair {} => self.on_remote_unpair(meta),
            // Pairing messages are not valid inside a session; heartbeats/bye are handled
            // by the session itself.
            other => tracing::debug!("ignoring {:?} from {}", std::mem::discriminant(&other), meta.peer.short()),
        }
    }

    fn on_hello(self: &Arc<Self>, meta: &SessionMeta, h: Hello) {
        if h.protocol != PROTOCOL_VERSION {
            tracing::warn!("{} speaks protocol {}, we speak {}", meta.peer.short(), h.protocol, PROTOCOL_VERSION);
            let st = self.state.lock().expect("state lock");
            if let Some(l) = st.sessions.get(&meta.peer).filter(|l| l.handle.meta.id == meta.id) {
                l.handle.close("incompatible protocol version");
            }
            return;
        }
        let name = sanitize_name(&h.name);
        let endpoints = self.sanitize_endpoints(&h.endpoints);
        if let Err(e) = self.trust.lock().expect("trust lock").update_seen(&meta.peer, &name, &endpoints) {
            tracing::warn!("could not persist peer update: {e}");
        }
        let active = negotiate(&self.manifest_for(&meta.peer), &h.manifest);
        if let Err(e) = self.trust.lock().expect("trust lock").update_features(&meta.peer, active.keys().cloned().collect()) {
            tracing::warn!("could not persist peer features: {e}");
        }
        let became_ready = {
            let mut st = self.state.lock().expect("state lock");
            match st.sessions.get_mut(&meta.peer).filter(|l| l.handle.meta.id == meta.id) {
                Some(l) => {
                    l.active = active;
                    l.remote_manifest = h.manifest.clone();
                    l.ready = true;
                    true
                }
                None => false,
            }
        };
        if became_ready {
            self.offer_datagrams(meta);
            self.notify_session(meta.peer, Some(meta.id));
            tracing::info!("connected to {name} ({}) via {} {}", meta.peer.short(), meta.kind.as_str(), meta.remote);
            self.sink.on_event(Event::PeerConnected {
                peer_id: meta.peer.to_hex(),
                name,
                transport: meta.kind.as_str().into(),
                address: meta.remote.to_string(),
            });
        }
    }

    fn on_closed(self: &Arc<Self>, meta: &SessionMeta, peer_reason: Option<&str>) {
        self.dgram_keys.lock().expect("dgram lock").retain(|_, k| k.session_id != meta.id);
        let was_ready = {
            let mut st = self.state.lock().expect("state lock");
            let current = st.sessions.get(&meta.peer).is_some_and(|l| l.handle.meta.id == meta.id);
            if !current {
                return; // superseded or unpaired; not a disconnect from the host's view
            }
            let l = st.sessions.remove(&meta.peer).expect("present");
            if let Some(ds) = st.dial.get_mut(&meta.peer) {
                ds.next_at = Instant::now();
            }
            l.ready
        };
        self.dial_wake.notify_one();
        if !was_ready {
            return;
        }
        if peer_reason == Some(SUPERSEDED) {
            // The peer closed this session because it has already switched to a better one;
            // its replacement may reach us a moment after this Bye did. Only report a
            // disconnect if no replacement shows up.
            let me = self.clone();
            let peer = meta.peer;
            tokio::spawn(async move {
                tokio::time::sleep(SUPERSEDE_GRACE).await;
                let replaced = me.state.lock().expect("state lock").sessions.get(&peer).is_some_and(|l| !l.handle.is_closed());
                if !replaced {
                    me.report_disconnected(peer);
                }
            });
            return;
        }
        self.report_disconnected(meta.peer);
    }

    fn report_disconnected(self: &Arc<Self>, peer: DeviceId) {
        self.notify_session(peer, None);
        let name = self.trust.lock().expect("trust lock").get(&peer).map(|p| p.name.clone()).unwrap_or_default();
        tracing::info!("disconnected from {name} ({})", peer.short());
        self.sink.on_event(Event::PeerDisconnected { peer_id: peer.to_hex(), name });
    }

    fn on_remote_unpair(self: &Arc<Self>, meta: &SessionMeta) {
        let live = {
            let mut st = self.state.lock().expect("state lock");
            if !st.sessions.get(&meta.peer).is_some_and(|l| l.handle.meta.id == meta.id) {
                return;
            }
            st.dial.remove(&meta.peer);
            st.beacon_seen.remove(&meta.peer);
            st.sessions.remove(&meta.peer)
        };
        if let Some(l) = live {
            l.handle.close("unpaired");
        }
        let removed = match self.trust.lock().expect("trust lock").remove(&meta.peer) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("failed to remove unpaired peer: {e}");
                None
            }
        };
        self.trust_gen.fetch_add(1, Ordering::SeqCst);
        if let Some(p) = removed {
            tracing::info!("{} unpaired us", p.name);
            self.sink.on_event(Event::Unpaired { peer_id: meta.peer.to_hex(), name: p.name, by_remote: true });
        }
    }

    // ---------------------------------------------------------------- plugin bus

    fn plugin(&self, id: &str) -> Option<Arc<dyn Plugin>> {
        if self.faulted.lock().expect("faulted lock").contains(id) {
            return None;
        }
        self.plugins.iter().find(|p| p.id() == id).cloned()
    }

    fn on_envelope(self: &Arc<Self>, meta: &SessionMeta, env: Envelope) {
        let allowed_version = {
            let st = self.state.lock().expect("state lock");
            st.sessions
                .get(&meta.peer)
                .filter(|l| l.handle.meta.id == meta.id && l.ready)
                .and_then(|l| l.active.get(&env.plugin).copied())
                .filter(|a| a.can_receive && a.version == env.version)
        };
        let Some(active) = allowed_version else {
            tracing::debug!("dropping envelope for inactive plugin {} from {}", env.plugin, meta.peer.short());
            return;
        };
        let Some(plugin) = self.plugin(&env.plugin) else { return };
        if !self.acl_for(&meta.peer, plugin.as_ref()).allow_receive {
            tracing::info!("ACL denied {} from {}", env.plugin, meta.peer.short());
            return;
        }
        let peer_name = self.trust.lock().expect("trust lock").get(&meta.peer).map(|p| p.name.clone()).unwrap_or_default();
        let ctx = PluginCtx { peer: meta.peer, peer_name, sink: self.sink.clone() };
        let me = self.clone();
        tokio::spawn(async move {
            let plugin_id = plugin.id().to_string();
            let p = plugin.clone();
            let res = tokio::spawn(async move { p.handle(&ctx, active.version, &env.msg_type, &env.payload) }).await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("plugin {plugin_id} rejected a message: {e}"),
                Err(je) if je.is_panic() => me.fault_plugin(&plugin_id, "panicked while handling a message"),
                Err(je) => tracing::warn!("plugin {plugin_id} task failed: {je}"),
            }
        });
    }

    /// Disable a misbehaving plugin for the life of this process and tell peers.
    fn fault_plugin(self: &Arc<Self>, plugin_id: &str, reason: &str) {
        tracing::error!("plugin {plugin_id} faulted: {reason}");
        self.faulted.lock().expect("faulted lock").insert(plugin_id.to_string());
        let peers: Vec<DeviceId> = self.state.lock().expect("state lock").sessions.keys().copied().collect();
        for peer in peers {
            let manifest = self.manifest_for(&peer);
            let mut st = self.state.lock().expect("state lock");
            if let Some(l) = st.sessions.get_mut(&peer) {
                l.active.remove(plugin_id);
                l.handle.try_send(Message::ManifestUpdate { manifest });
            }
        }
        self.sink.on_event(Event::PluginFaulted { plugin_id: plugin_id.into(), reason: reason.into() });
    }

    async fn send_envelope(&self, peer: DeviceId, plugin_id: &str, msg_type: &str, payload: Vec<u8>) -> Result<()> {
        if !self.trust.lock().expect("trust lock").contains(&peer) {
            return Err(Error::NotFound("no such paired device".into()));
        }
        let plugin = self.plugin(plugin_id).ok_or_else(|| Error::NotFound(format!("plugin {plugin_id} unavailable")))?;
        if !self.acl_for(&peer, plugin.as_ref()).allow_send {
            return Err(Error::Unauthorized);
        }
        let (handle, version, seq) = {
            let mut st = self.state.lock().expect("state lock");
            let l = st
                .sessions
                .get_mut(&peer)
                .filter(|l| l.ready && !l.handle.is_closed())
                .ok_or_else(|| Error::NotFound("device is not connected".into()))?;
            let a = l
                .active
                .get(plugin_id)
                .filter(|a| a.can_send)
                .copied()
                .ok_or_else(|| Error::NotFound(format!("the other device does not accept {plugin_id}")))?;
            l.seq += 1;
            (l.handle.clone(), a.version, l.seq)
        };
        handle
            .send(Message::Envelope(Envelope {
                plugin: plugin_id.into(),
                version,
                msg_type: msg_type.into(),
                seq,
                payload,
            }))
            .await
    }

    // ---------------------------------------------------------------- inbound

    async fn run_listener(self: Arc<Self>, listener: TcpListener) {
        loop {
            let accepted = tokio::select! {
                _ = self.cancel.cancelled() => break,
                r = listener.accept() => r,
            };
            match accepted {
                Ok((stream, addr)) => {
                    let Ok(permit) = self.handshake_sem.clone().try_acquire_owned() else {
                        tracing::warn!("too many concurrent handshakes, dropping {addr}");
                        continue;
                    };
                    let me = self.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = me.handle_inbound(stream, addr).await {
                            tracing::debug!("inbound connection from {addr} rejected: {e}");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    async fn handle_inbound(self: &Arc<Self>, s: TcpStream, addr: SocketAddr) -> Result<()> {
        s.set_nodelay(true).ok();
        let addr = SocketAddr::new(net::canonical(addr.ip()), addr.port());
        let local_ip = s.local_addr().ok().map(|a| net::canonical(a.ip()));
        // Only accept on interfaces we currently consider ours; a session on a vanished
        // address would be torn down at the next address check anyway.
        if let Some(ip) = local_ip
            && !self.local_addrs.lock().expect("addr lock").iter().any(|a| a.ip == ip)
        {
            return Err(Error::protocol(format!("connection on non-local address {ip}")));
        }
        self.handle_stream(Box::new(s), addr.to_string(), TransportKind::classify(&addr), local_ip).await
    }

    /// Serve one inbound connection on any transport.
    async fn handle_stream(
        self: &Arc<Self>,
        mut s: BoxIo,
        addr: String,
        kind: TransportKind,
        local_ip: Option<IpAddr>,
    ) -> Result<()> {
        let mode = tokio::time::timeout(HANDSHAKE_TIMEOUT, wire::read_preamble(&mut s)).await??;
        match mode {
            wire::MODE_SESSION => {
                let authorize = |pk: &[u8; KEY_LEN]| {
                    self.trust.lock().expect("trust lock").contains(&DeviceId::from_public_key(pk))
                };
                let (ts, remote) = tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    noise::respond(&mut s, mode, &self.identity, None, authorize),
                )
                .await??;
                let peer = DeviceId::from_public_key(&remote);
                let (r, w) = noise::split(s, ts);
                let meta = SessionMeta {
                    id: self.next_id.fetch_add(1, Ordering::SeqCst),
                    peer,
                    kind,
                    remote: addr,
                    local_ip,
                    initiator: peer,
                    created: Instant::now(),
                };
                self.install(meta, r, w);
                Ok(())
            }
            wire::MODE_PAIRING => {
                tracing::info!("pairing connection from {addr}");
                self.pair_as_responder(s).await
            }
            wire::MODE_NEARBY => self.pair_nearby_responder(s, addr).await,
            _ => Err(Error::protocol("unknown mode")),
        }
    }

    // ---------------------------------------------------------------- pairing

    fn store_peer(&self, public_key: [u8; KEY_LEN], info: &PairInfo) -> Result<String> {
        let beacon_key: [u8; 32] = info
            .beacon_key
            .as_slice()
            .try_into()
            .map_err(|_| Error::protocol("peer sent a malformed beacon key"))?;
        let name = sanitize_name(&info.name);
        let peer = Peer {
            id: DeviceId::from_public_key(&public_key),
            public_key,
            name: name.clone(),
            paired_at: unix_now(),
            beacon_key: Zeroizing::new(beacon_key),
            endpoints: self.sanitize_endpoints(&info.endpoints),
            plugin_acls: BTreeMap::new(),
            features: Vec::new(),
        };
        self.trust.lock().expect("trust lock").upsert(peer)?;
        self.trust_gen.fetch_add(1, Ordering::SeqCst);
        Ok(name)
    }

    async fn pair_as_initiator(&self, mut s: BoxIo, u: &PairingUri) -> Result<String> {
        let ts = noise::initiate(&mut s, wire::MODE_PAIRING, &self.identity, &u.public_key, Some(&u.token)).await?;
        let (mut r, mut w) = noise::split(s, ts);
        // We speak first: the responder's successful decryption proves we hold the PSK.
        self.finish_pair_initiator(&mut r, &mut w, u.public_key).await
    }

    /// Exchange pairing records (initiator side) and commit the peer.
    async fn finish_pair_initiator<R, W>(&self, r: &mut noise::ChannelReader<R>, w: &mut noise::ChannelWriter<W>, remote: [u8; KEY_LEN]) -> Result<String>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        session::send_message(w, &Message::PairInfo(self.pair_info())).await?;
        let Message::PairInfo(info) = session::recv_message(r).await? else {
            return Err(Error::protocol("expected pair_info"));
        };
        let name = self.store_peer(remote, &info)?;
        session::send_message(w, &Message::PairAck {}).await?;
        w.shutdown().await;
        Ok(name)
    }

    /// Exchange pairing records (responder side) and commit the peer.
    async fn finish_pair_responder<R, W>(&self, r: &mut noise::ChannelReader<R>, w: &mut noise::ChannelWriter<W>, remote: [u8; KEY_LEN]) -> Result<String>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let Message::PairInfo(info) = session::recv_message(r).await? else {
            return Err(Error::protocol("expected pair_info"));
        };
        session::send_message(w, &Message::PairInfo(self.pair_info())).await?;
        let Message::PairAck {} = session::recv_message(r).await? else {
            return Err(Error::protocol("expected pair_ack"));
        };
        let name = self.store_peer(remote, &info)?;
        w.shutdown().await;
        Ok(name)
    }

    async fn pair_as_responder(self: &Arc<Self>, mut s: BoxIo) -> Result<()> {
        // Only while a pairing window is open, and one attempt at a time.
        let (offer_id, token) = {
            let mut st = self.state.lock().expect("state lock");
            match &st.offer {
                Some(o) if !o.is_expired() && !st.pairing_busy => {
                    let v = (o.id, o.token.clone());
                    st.pairing_busy = true;
                    v
                }
                _ => {
                    tracing::info!("rejected pairing connection: no pairing window is open (or one is in progress)");
                    return Err(Error::Unauthorized);
                }
            }
        };
        let _guard = StateGuard(&self.state, |st: &mut State| st.pairing_busy = false);

        let res: Result<(DeviceId, String)> = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            let (ts, remote) = noise::respond(&mut s, wire::MODE_PAIRING, &self.identity, Some(&token), |_| true).await?;
            let peer = DeviceId::from_public_key(&remote);
            if peer == self.identity.id() {
                return Err(Error::protocol("peer presented our own key"));
            }
            let (mut r, mut w) = noise::split(s, ts);
            // Decrypting the initiator's first record proves it holds the PSK from our QR code.
            let name = self.finish_pair_responder(&mut r, &mut w, remote).await?;
            Ok((peer, name))
        })
        .await
        .unwrap_or(Err(Error::Timeout));

        match res {
            Ok((peer, name)) => {
                {
                    let mut st = self.state.lock().expect("state lock");
                    if st.offer.as_ref().is_some_and(|o| o.id == offer_id) {
                        st.offer = None; // single use
                    }
                }
                self.after_paired(peer, &name);
                Ok(())
            }
            Err(e) => {
                tracing::warn!("pairing attempt failed: {e}");
                self.sink.on_event(Event::PairingFailed { reason: e.to_string() });
                Err(e)
            }
        }
    }

    async fn pair_nearby_responder(self: &Arc<Self>, mut s: BoxIo, addr: String) -> Result<()> {
        // Only while our pairing menu is open, one attempt at a time, rate limited.
        let window_id = {
            let mut st = self.state.lock().expect("state lock");
            let busy = st.sas_busy;
            let Some(w) = st.nearby.as_mut().filter(|w| Instant::now() < w.expires) else {
                tracing::info!("rejected nearby pairing from {addr}: pairing menu is not open");
                return Err(Error::Unauthorized);
            };
            if busy || w.last_attempt.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                tracing::info!("rejected nearby pairing from {addr}: busy");
                return Err(Error::Unauthorized);
            }
            w.last_attempt = Some(Instant::now());
            let id = w.id;
            st.sas_busy = true;
            id
        };
        let _busy = StateGuard(&self.state, |st: &mut State| st.sas_busy = false);
        tracing::info!("nearby pairing request from {addr}");

        let res: Result<(DeviceId, String)> = async {
            let xx = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::respond_xx(&mut s, &self.identity)).await??;
            let peer = DeviceId::from_public_key(&xx.remote_static);
            if peer == self.identity.id() {
                return Err(Error::protocol("peer presented our own key"));
            }
            let (mut r, mut w) = noise::split(s, xx.transport);
            self.sas_flow(&mut r, &mut w, false, &xx.handshake_hash).await?;
            let name = tokio::time::timeout(HANDSHAKE_TIMEOUT, self.finish_pair_responder(&mut r, &mut w, xx.remote_static))
                .await??;
            Ok((peer, name))
        }
        .await;

        match res {
            Ok((peer, name)) => {
                self.after_paired(peer, &name);
                self.end_nearby(Some(window_id));
                Ok(())
            }
            Err(e) => {
                tracing::warn!("nearby pairing from {addr} failed: {e}");
                let too_many = {
                    let mut st = self.state.lock().expect("state lock");
                    match st.nearby.as_mut().filter(|w| w.id == window_id) {
                        Some(w) => {
                            w.failures += 1;
                            w.failures >= sas::MAX_FAILED_ATTEMPTS
                        }
                        None => false,
                    }
                };
                self.sink.on_event(Event::PairingFailed { reason: e.to_string() });
                if too_many {
                    tracing::warn!("closing nearby pairing after {} failed attempts", sas::MAX_FAILED_ATTEMPTS);
                    self.end_nearby(Some(window_id));
                }
                Err(e)
            }
        }
    }

    /// Commit/reveal, show the code, and wait for both users to confirm. Returns the peer's
    /// self-reported name (for display only; identity is its static key).
    async fn sas_flow<R, W>(&self, r: &mut noise::ChannelReader<R>, w: &mut noise::ChannelWriter<W>, initiator: bool, h: &[u8]) -> Result<String>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let my_name = self.cfg.device_name.clone();
        let mut nonce = [0u8; 32];
        rand::fill(&mut nonce);
        let as32 = |v: Vec<u8>| -> Result<[u8; 32]> { v.try_into().map_err(|_| Error::protocol("bad nonce length")) };

        let step = async {
            if initiator {
                session::send_message(w, &Message::SasCommit { name: my_name, commitment: sas::commitment(h, &nonce).to_vec() }).await?;
                let Message::SasNonce { name, nonce: nr } = session::recv_message(r).await? else {
                    return Err(Error::protocol("expected sas_nonce"));
                };
                session::send_message(w, &Message::SasReveal { nonce: nonce.to_vec() }).await?;
                Ok((name, nonce, as32(nr)?))
            } else {
                let Message::SasCommit { name, commitment } = session::recv_message(r).await? else {
                    return Err(Error::protocol("expected sas_commit"));
                };
                session::send_message(w, &Message::SasNonce { name: my_name, nonce: nonce.to_vec() }).await?;
                let Message::SasReveal { nonce: ni } = session::recv_message(r).await? else {
                    return Err(Error::protocol("expected sas_reveal"));
                };
                let ni = as32(ni)?;
                let ok: bool = subtle::ConstantTimeEq::ct_eq(&sas::commitment(h, &ni)[..], &commitment[..]).into();
                if !ok {
                    return Err(Error::Pairing("the other device broke its commitment (possible attack); pairing aborted".into()));
                }
                Ok((name, ni, nonce))
            }
        };
        let (peer_name, ni, nr) = tokio::time::timeout(HANDSHAKE_TIMEOUT, step).await??;
        let peer_name = sanitize_name(&peer_name);
        let code = sas::code(h, &ni, &nr);

        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.state.lock().expect("state lock").pending_sas.insert(request_id, tx);
        self.sink.on_event(Event::SasConfirmRequest { request_id, name: peer_name.clone(), code });
        let decision = self.sas_decide(r, w, rx).await;
        self.state.lock().expect("state lock").pending_sas.remove(&request_id);
        self.sink.on_event(Event::SasDismissed { request_id });
        decision.map(|_| peer_name)
    }

    /// Wait for the local user's verdict and the peer's, in either order.
    async fn sas_decide<R, W>(&self, r: &mut noise::ChannelReader<R>, w: &mut noise::ChannelWriter<W>, mut rx: oneshot::Receiver<bool>) -> Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let deadline = tokio::time::sleep(sas::CONFIRM_TIMEOUT);
        tokio::pin!(deadline);
        // Created once and polled to completion: reads are not cancel-safe.
        let remote = session::recv_message(r);
        tokio::pin!(remote);
        let (mut local_ok, mut remote_ok) = (false, false);
        while !(local_ok && remote_ok) {
            tokio::select! {
                _ = &mut deadline => {
                    let _ = session::send_message(w, &Message::SasConfirm { accept: false }).await;
                    return Err(Error::Pairing("nobody confirmed the code in time".into()));
                }
                d = &mut rx, if !local_ok => {
                    let accept = d.unwrap_or(false);
                    session::send_message(w, &Message::SasConfirm { accept }).await?;
                    if !accept {
                        return Err(Error::Pairing("pairing was rejected on this device".into()));
                    }
                    local_ok = true;
                }
                m = &mut remote, if !remote_ok => {
                    match m? {
                        Message::SasConfirm { accept: true } => remote_ok = true,
                        Message::SasConfirm { accept: false } => {
                            return Err(Error::Pairing("the other device rejected the pairing".into()));
                        }
                        _ => return Err(Error::protocol("expected sas_confirm")),
                    }
                }
            }
        }
        Ok(())
    }

    /// Close the nearby window (only `id`'s window, if given).
    fn end_nearby(&self, id: Option<u64>) {
        let ended = {
            let mut st = self.state.lock().expect("state lock");
            let matches = st.nearby.as_ref().is_some_and(|w| id.is_none_or(|i| i == w.id));
            if matches {
                st.nearby = None;
                st.nearby_seen.clear();
            }
            matches
        };
        if ended {
            self.ble_wake.notify_one();
            self.sink.on_event(Event::NearbyEnded);
        }
    }

    /// Broadcast nearby-pairing beacons while the window `id` is open; prune stale entries.
    async fn run_nearby(self: Arc<Self>, id: u64) {
        let sock = match make_broadcast_socket() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("cannot create nearby beacon socket: {e}");
                return;
            }
        };
        loop {
            let (pkt, pruned) = {
                let mut st = self.state.lock().expect("state lock");
                let Some(w) = st.nearby.as_ref().filter(|w| w.id == id) else { return };
                if Instant::now() >= w.expires {
                    drop(st);
                    self.end_nearby(Some(id));
                    return;
                }
                let pkt = PairBeacon {
                    offer_id: w.offer_id,
                    port: self.bound_port.load(Ordering::SeqCst),
                    name: self.cfg.device_name.clone(),
                }
                .encode();
                let before = st.nearby_seen.len();
                st.nearby_seen.retain(|_, s| s.seen.elapsed() < sas::NEARBY_STALE);
                (pkt, st.nearby_seen.len() != before)
            };
            if pruned {
                self.sink.on_event(Event::NearbyChanged);
            }
            for t in self.broadcast_targets() {
                let _ = sock.send_to(&pkt, SocketAddr::new(IpAddr::V4(t), self.cfg.beacon_port)).await;
            }
            tokio::select! {
                _ = self.cancel.cancelled() => return,
                _ = tokio::time::sleep(sas::NEARBY_BEACON_INTERVAL) => {}
            }
        }
    }

    fn on_pair_beacon(&self, b: PairBeacon, src: SocketAddr) {
        let addr = SocketAddr::new(net::canonical(src.ip()), b.port);
        let changed = {
            let mut st = self.state.lock().expect("state lock");
            let Some(w) = st.nearby.as_ref() else { return };
            if w.offer_id == b.offer_id {
                return; // our own beacon
            }
            let key: [u8; 6] = b.offer_id[..6].try_into().expect("6 bytes");
            let name = sanitize_name(&b.name);
            let now = Instant::now();
            match st.nearby_seen.get_mut(&key) {
                // A device reachable over several paths (or loopback when testing on one
                // machine) sends the same beacon from several source addresses. Keep the
                // first address, upgrading only from loopback, so the list doesn't flap.
                Some(s) => {
                    let first_lan = s.addr.is_none();
                    match s.addr {
                        Some(a) if a.ip().is_loopback() && !addr.ip().is_loopback() => s.addr = Some(addr),
                        None => s.addr = Some(addr),
                        _ => {}
                    }
                    s.seen = now;
                    let renamed = s.name != name;
                    s.name = name;
                    renamed || first_lan
                }
                None => {
                    tracing::debug!("nearby device {:?} at {addr}", name);
                    st.nearby_seen.insert(key, NearbySeen { name, addr: Some(addr), bt: None, seen: now });
                    true
                }
            }
        };
        if changed {
            self.sink.on_event(Event::NearbyChanged);
        }
    }

    fn on_ble_presence(&self, address: &str, hint: [u8; 6], psm: u16) {
        let id = {
            let bucket = beacon::current_bucket();
            let generation = self.trust_gen.load(Ordering::SeqCst);
            let mut cache = self.ble_hints.lock().expect("ble hint lock");
            if cache.0 != bucket || cache.1 != generation {
                let mut map = HashMap::new();
                for p in self.trust.lock().expect("trust lock").all() {
                    for b in [bucket.saturating_sub(1), bucket, bucket + 1] {
                        map.insert(ble::presence_hint(&p.beacon_key, b), p.id);
                    }
                }
                *cache = (bucket, generation, map);
            }
            cache.2.get(&hint).copied()
        };
        let Some(id) = id else { return }; // a stranger
        let kick = {
            let mut st = self.state.lock().expect("state lock");
            st.bt_seen.insert(id, BtSighting { address: address.to_string(), psm, seen: Instant::now() });
            let connected = st.sessions.get(&id).is_some_and(|l| !l.handle.is_closed());
            if connected {
                false
            } else {
                // In range but not connected: try every path now (Wi-Fi first, then Bluetooth).
                let ds = st.dial.entry(id).or_insert_with(DialState::new);
                if ds.last_bt_kick.is_none_or(|t| t.elapsed() >= BT_KICK_INTERVAL) {
                    ds.reset();
                    ds.last_bt_kick = Some(Instant::now());
                    true
                } else {
                    false
                }
            }
        };
        if kick {
            tracing::debug!("{} is in Bluetooth range", id.short());
            self.dial_wake.notify_one();
        }
    }

    fn on_ble_pairing(&self, address: &str, offer: [u8; 6], psm: u16, name: Option<&str>) {
        let changed = {
            let mut st = self.state.lock().expect("state lock");
            let Some(w) = st.nearby.as_ref() else { return };
            if w.offer_id[..6] == offer {
                return;
            }
            let now = Instant::now();
            let bt = Some((address.to_string(), psm));
            match st.nearby_seen.get_mut(&offer) {
                Some(s) => {
                    let first_bt = s.bt.is_none();
                    s.bt = bt;
                    s.seen = now;
                    first_bt && s.addr.is_none()
                }
                None => {
                    let name = sanitize_name(name.unwrap_or("Bluetooth device"));
                    tracing::debug!("nearby device {:?} over Bluetooth ({address})", name);
                    st.nearby_seen.insert(offer, NearbySeen { name, addr: None, bt, seen: now });
                    true
                }
            }
        };
        if changed {
            self.sink.on_event(Event::NearbyChanged);
        }
    }

    /// What we should be advertising right now.
    fn desired_advert(&self) -> AdvertSpec {
        let psm = self.bt_psm.load(Ordering::SeqCst);
        let offer = self.state.lock().expect("state lock").nearby.as_ref().map(|w| w.offer_id);
        match offer {
            // While the pairing menu is open, advertise the pairing offer and our name.
            Some(o) => AdvertSpec {
                service_data: BleAdvert::Pairing { offer: o[..6].try_into().expect("6 bytes"), psm }.encode(),
                local_name: Some(self.cfg.device_name.clone()),
            },
            // Otherwise only the rotating hint: no name, nothing linkable for strangers.
            None => AdvertSpec {
                service_data: BleAdvert::Presence { hint: ble::presence_hint(&self.beacon_key, beacon::current_bucket()), psm }
                    .encode(),
                local_name: None,
            },
        }
    }

    /// Keep the host's advertisement in sync with hint rotation and the pairing menu.
    async fn run_ble_advertiser(self: Arc<Self>) {
        let mut last: Option<(usize, AdvertSpec)> = None; // (platform identity, advert)
        loop {
            let platform = self.bt.lock().expect("bt lock").clone();
            if let Some(p) = &platform {
                let key = Arc::as_ptr(p) as *const () as usize;
                let spec = self.desired_advert();
                if last.as_ref().is_none_or(|(k, s)| *k != key || *s != spec) {
                    p.set_fast_scan(spec.local_name.is_some());
                    p.set_advertisement(Some(spec.clone()));
                    last = Some((key, spec));
                }
            } else {
                last = None;
            }
            // Wake at the next hint rotation, or when something changes.
            let secs = beacon::BUCKET_SECS - (unix_now() % beacon::BUCKET_SECS);
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    if let Some(p) = platform {
                        p.set_advertisement(None);
                    }
                    break;
                }
                _ = self.ble_wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(secs.clamp(1, 30))) => {}
            }
        }
    }

    /// Give the peer a fresh key for datagrams to us (IP sessions only; Bluetooth sessions
    /// carry datagrams inside the stream).
    fn offer_datagrams(&self, meta: &SessionMeta) {
        if meta.kind == TransportKind::Bluetooth {
            return;
        }
        let Some(udp) = self.udp.get() else { return };
        let Ok(local) = udp.local_addr() else { return };
        let mut conn_id = [0u8; datagram::CONN_ID_LEN];
        let mut key = Zeroizing::new([0u8; 32]);
        rand::fill(&mut conn_id);
        rand::fill(&mut key[..]);
        self.dgram_keys
            .lock()
            .expect("dgram lock")
            .insert(conn_id, RxKey { peer: meta.peer, session_id: meta.id, key: OpenKey::new(&key) });
        let st = self.state.lock().expect("state lock");
        if let Some(l) = st.sessions.get(&meta.peer).filter(|l| l.handle.meta.id == meta.id) {
            l.handle.try_send(Message::DatagramOffer { conn_id: conn_id.to_vec(), key: key.to_vec(), udp_port: local.port() });
        }
    }

    fn on_datagram_offer(&self, meta: &SessionMeta, conn_id: Vec<u8>, key: Vec<u8>, udp_port: u16) {
        let (Ok(conn_id), Ok(key)) = (<[u8; 8]>::try_from(conn_id.as_slice()), <[u8; 32]>::try_from(key.as_slice())) else {
            tracing::debug!("malformed datagram offer from {}", meta.peer.short());
            return;
        };
        // Datagrams go to the same IP the session runs over.
        let Ok(remote) = meta.remote.parse::<SocketAddr>() else { return };
        if udp_port == 0 {
            return;
        }
        let addr = SocketAddr::new(remote.ip(), udp_port);
        let key = Zeroizing::new(key);
        let mut st = self.state.lock().expect("state lock");
        if let Some(l) = st.sessions.get_mut(&meta.peer).filter(|l| l.handle.meta.id == meta.id) {
            l.dgram_tx = Some((SealKey::new(conn_id, &key), addr));
            tracing::debug!("datagram path to {} via udp {addr}", meta.peer.short());
        }
    }

    fn send_datagram(&self, peer: &DeviceId, plugin_id: &str, payload: &[u8]) -> Result<bool> {
        let plugin = self.plugin(plugin_id).ok_or_else(|| Error::NotFound(format!("plugin {plugin_id} unavailable")))?;
        let channel = plugin.datagram_channel().ok_or_else(|| Error::Invalid(format!("{plugin_id} has no datagram channel")))?;
        if !self.acl_for(peer, plugin.as_ref()).allow_send {
            return Err(Error::Unauthorized);
        }
        let mut st = self.state.lock().expect("state lock");
        let l = st
            .sessions
            .get_mut(peer)
            .filter(|l| l.ready && !l.handle.is_closed())
            .ok_or_else(|| Error::NotFound("device is not connected".into()))?;
        if !l.active.get(plugin_id).is_some_and(|a| a.can_send) {
            return Err(Error::NotFound(format!("the other device does not accept {plugin_id}")));
        }
        if let (Some((seal, addr)), Some(udp)) = (l.dgram_tx.as_mut(), self.udp.get()) {
            let Some(pkt) = seal.seal(channel, payload) else { return Err(Error::Invalid("datagram too large".into())) };
            // Non-blocking: a full socket buffer means the network is behind; drop.
            return Ok(udp.try_send_to(&pkt, *addr).is_ok());
        }
        if payload.len() > datagram::MAX_DATAGRAM_PAYLOAD {
            return Err(Error::Invalid("datagram too large".into()));
        }
        let mut body = Vec::with_capacity(1 + payload.len());
        body.push(channel);
        body.extend_from_slice(payload);
        Ok(l.handle.try_send_datagram(body))
    }

    async fn run_udp_rx(self: Arc<Self>, sock: Arc<UdpSocket>) {
        let mut buf = vec![0u8; 2048];
        loop {
            let r = tokio::select! {
                _ = self.cancel.cancelled() => break,
                r = sock.recv_from(&mut buf) => r,
            };
            let Ok((n, _src)) = r else { continue };
            let pkt = &buf[..n];
            let Some(cid) = datagram::conn_id(pkt) else { continue };
            let opened = {
                let mut keys = self.dgram_keys.lock().expect("dgram lock");
                let Some(k) = keys.get_mut(&cid) else { continue }; // unknown: drop silently
                k.key.open(pkt).map(|(ch, payload)| (k.peer, k.session_id, ch, payload))
            };
            if let Some((peer, session_id, channel, payload)) = opened {
                self.deliver_datagram(peer, Some(session_id), channel, &payload);
            }
        }
    }

    /// Route an authenticated datagram to its plugin, with the same negotiation, ACL and
    /// fault-isolation rules as messages.
    fn deliver_datagram(self: &Arc<Self>, peer: DeviceId, session_id: Option<u64>, channel: u8, payload: &[u8]) {
        let plugin = {
            let faulted = self.faulted.lock().expect("faulted lock");
            self.plugins.iter().find(|p| p.datagram_channel() == Some(channel) && !faulted.contains(p.id())).cloned()
        };
        let Some(plugin) = plugin else { return };
        let allowed = {
            let st = self.state.lock().expect("state lock");
            st.sessions
                .get(&peer)
                .filter(|l| l.ready && session_id.is_none_or(|id| id == l.handle.meta.id))
                .and_then(|l| l.active.get(plugin.id()))
                .is_some_and(|a| a.can_receive)
        };
        if !allowed || !self.acl_for(&peer, plugin.as_ref()).allow_receive {
            return;
        }
        let peer_name = self.trust.lock().expect("trust lock").get(&peer).map(|p| p.name.clone()).unwrap_or_default();
        let ctx = PluginCtx { peer, peer_name, sink: self.sink.clone() };
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| plugin.handle_datagram(&ctx, payload)));
        if res.is_err() {
            self.fault_plugin(plugin.id(), "panicked while handling a datagram");
        }
    }

    fn stream_plugin(&self, channel: u8) -> Option<Arc<dyn Plugin>> {
        let faulted = self.faulted.lock().expect("faulted lock");
        self.plugins.iter().find(|p| p.stream_channel() == Some(channel) && !faulted.contains(p.id())).cloned()
    }

    fn ctx_for(&self, peer: DeviceId) -> PluginCtx {
        let peer_name = self.trust.lock().expect("trust lock").get(&peer).map(|p| p.name.clone()).unwrap_or_default();
        PluginCtx { peer, peer_name, sink: self.sink.clone() }
    }

    /// Route a stream record to its plugin: only from the current ready session, only if the
    /// plugin is negotiated for receiving and allowed by the ACL.
    fn deliver_stream(self: &Arc<Self>, meta: &SessionMeta, mut body: Vec<u8>) {
        let channel = body[0];
        let Some(plugin) = self.stream_plugin(channel) else { return };
        let allowed = {
            let st = self.state.lock().expect("state lock");
            st.sessions
                .get(&meta.peer)
                .filter(|l| l.ready && l.handle.meta.id == meta.id)
                .and_then(|l| l.active.get(plugin.id()))
                .is_some_and(|a| a.can_receive)
        };
        if !allowed || !self.acl_for(&meta.peer, plugin.as_ref()).allow_receive {
            return;
        }
        body.remove(0);
        let ctx = self.ctx_for(meta.peer);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| plugin.handle_stream(&ctx, meta.id, body)));
        if res.is_err() {
            self.fault_plugin(plugin.id(), "panicked while handling stream data");
        }
    }

    /// Tell stream plugins that the session to `peer` changed (`None`: gone).
    fn notify_session(self: &Arc<Self>, peer: DeviceId, session_id: Option<u64>) {
        let plugins: Vec<_> = {
            let faulted = self.faulted.lock().expect("faulted lock");
            self.plugins.iter().filter(|p| p.stream_channel().is_some() && !faulted.contains(p.id())).cloned().collect()
        };
        if plugins.is_empty() {
            return;
        }
        let ctx = self.ctx_for(peer);
        for p in plugins {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.session_changed(&ctx, session_id)));
            if res.is_err() {
                self.fault_plugin(p.id(), "panicked on a connection change");
            }
        }
    }

    fn after_paired(&self, peer: DeviceId, name: &str) {
        tracing::info!("paired with {name} ({})", peer.short());
        self.state.lock().expect("state lock").dial.entry(peer).or_insert_with(DialState::new).reset();
        self.sink.on_event(Event::PairingSucceeded { peer_id: peer.to_hex(), name: name.to_string() });
        self.dial_wake.notify_one();
    }

    // ---------------------------------------------------------------- outbound

    fn candidates(
        &self,
        e: &Endpoints,
        local: &[LocalAddr],
        beacon: Option<SocketAddr>,
        bt: Option<(String, u16)>,
    ) -> Vec<(Target, TransportKind)> {
        let has_ts = local.iter().any(|l| net::is_tailscale(&l.ip));
        let mut out = Vec::new();
        if let Some(b) = beacon {
            out.push((Target::Tcp(b), TransportKind::Lan));
        }
        if e.port != 0 {
            for ip in &e.addrs {
                let ip = net::canonical(*ip);
                if !self.addr_ok(&ip) {
                    continue;
                }
                let sa = SocketAddr::new(ip, e.port);
                if net::is_tailscale(&ip) {
                    if has_ts {
                        out.push((Target::Tcp(sa), TransportKind::Tailscale));
                    }
                } else if local.iter().any(|l| !net::is_tailscale(&l.ip) && net::same_subnet(l, &ip)) {
                    out.push((Target::Tcp(sa), TransportKind::Lan));
                }
            }
        }
        if let Some((address, psm)) = bt
            && psm != 0
            && self.bt.lock().expect("bt lock").is_some()
        {
            out.push((Target::Bt { address, psm }, TransportKind::Bluetooth));
        }
        let mut seen = HashSet::new();
        out.retain(|(a, _)| seen.insert(a.clone()));
        out.sort_by_key(|(_, k)| std::cmp::Reverse(k.priority()));
        out
    }

    async fn run_dialer(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                _ = self.dial_wake.notified() => {}
                _ = tokio::time::sleep(DIAL_TICK) => {}
            }
            self.dial_round();
        }
    }

    fn dial_round(self: &Arc<Self>) {
        let local = self.local_addrs.lock().expect("addr lock").clone();
        let peers: Vec<(DeviceId, [u8; KEY_LEN], Endpoints)> = {
            let t = self.trust.lock().expect("trust lock");
            t.all().map(|p| (p.id, p.public_key, p.endpoints.clone())).collect()
        };
        let now = Instant::now();
        let mut to_dial = Vec::new();
        {
            let mut st = self.state.lock().expect("state lock");
            for (id, pk, endpoints) in peers {
                let current = st.sessions.get(&id).filter(|l| !l.handle.is_closed()).map(|l| l.handle.meta.kind);
                let beacon = st.beacon_seen.get(&id).filter(|(_, t)| t.elapsed() < BEACON_FRESH).map(|(a, _)| *a);
                let bt = st
                    .bt_seen
                    .get(&id)
                    .filter(|b| b.seen.elapsed() < BT_FRESH)
                    .map(|b| (b.address.clone(), b.psm));
                let mut cands = self.candidates(&endpoints, &local, beacon, bt);
                if let Some(k) = current {
                    cands.retain(|(_, ck)| ck.priority() > k.priority());
                }
                if cands.is_empty() {
                    continue;
                }
                let ds = st.dial.entry(id).or_insert_with(DialState::new);
                if ds.in_progress {
                    continue;
                }
                let promotion = current.is_some();
                if promotion {
                    if now < ds.promo_next_at {
                        continue;
                    }
                    ds.promo_next_at = now + PROMOTION_INTERVAL;
                } else if now < ds.next_at {
                    continue;
                }
                ds.in_progress = true;
                to_dial.push((id, pk, cands, promotion));
            }
        }
        for (id, pk, cands, promotion) in to_dial {
            tokio::spawn(self.clone().dial_peer(id, pk, cands, promotion));
        }
    }

    async fn dial_peer(self: Arc<Self>, id: DeviceId, pk: [u8; KEY_LEN], cands: Vec<(Target, TransportKind)>, promotion: bool) {
        let mut ok = false;
        for (addr, kind) in cands {
            match self.dial_one(id, &pk, &addr, kind).await {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) => tracing::debug!("dial {} at {addr} failed: {e}", id.short()),
            }
        }
        let mut st = self.state.lock().expect("state lock");
        if let Some(ds) = st.dial.get_mut(&id) {
            ds.in_progress = false;
            if ok {
                ds.delay = DIAL_MIN_BACKOFF;
            } else if !promotion {
                ds.next_at = Instant::now() + ds.delay;
                ds.delay = (ds.delay * 2).min(DIAL_MAX_BACKOFF);
            }
        }
    }

    /// Open a raw byte stream to a target (no handshake yet).
    /// Returns the stream and, for TCP, our local IP on it.
    async fn connect_target(&self, target: &Target) -> Result<(BoxIo, Option<IpAddr>)> {
        match target {
            Target::Tcp(addr) => {
                let s = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(*addr)).await??;
                s.set_nodelay(true).ok();
                let local_ip = s.local_addr().ok().map(|a| net::canonical(a.ip()));
                Ok((Box::new(s), local_ip))
            }
            Target::Bt { address, psm } => {
                let platform = self.bt.lock().expect("bt lock").clone().ok_or_else(|| Error::protocol("Bluetooth is unavailable"))?;
                let s = tokio::time::timeout(BT_CONNECT_TIMEOUT, platform.connect(address.clone(), *psm)).await??;
                Ok((s, None))
            }
        }
    }

    async fn dial_one(self: &Arc<Self>, id: DeviceId, pk: &[u8; KEY_LEN], addr: &Target, kind: TransportKind) -> Result<()> {
        let (mut s, local_ip) = self.connect_target(addr).await?;
        let ts = tokio::time::timeout(HANDSHAKE_TIMEOUT, noise::initiate(&mut s, wire::MODE_SESSION, &self.identity, pk, None))
            .await??;
        let (r, w) = noise::split(s, ts);
        let meta = SessionMeta {
            id: self.next_id.fetch_add(1, Ordering::SeqCst),
            peer: id,
            kind,
            remote: addr.to_string(),
            local_ip,
            initiator: self.identity.id(),
            created: Instant::now(),
        };
        self.install(meta, r, w);
        Ok(())
    }

    // ---------------------------------------------------------------- beacons

    /// Limited broadcast plus each LAN interface's directed broadcast (never Tailscale).
    fn broadcast_targets(&self) -> Vec<Ipv4Addr> {
        let mut targets: Vec<Ipv4Addr> = vec![Ipv4Addr::BROADCAST];
        for a in self.local_addrs.lock().expect("addr lock").iter() {
            if net::is_tailscale(&a.ip) {
                continue;
            }
            if let Some(b) = net::directed_broadcast(a) {
                targets.push(b);
            }
            if self.cfg.advertise_loopback
                && let IpAddr::V4(v4) = a.ip
                && v4.is_loopback()
            {
                targets.push(v4);
            }
        }
        targets.sort();
        targets.dedup();
        targets
    }

    async fn run_beacon_tx(self: Arc<Self>) {
        let sock = match make_broadcast_socket() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("cannot create beacon socket: {e}");
                return;
            }
        };
        loop {
            let port = self.bound_port.load(Ordering::SeqCst);
            let pkt = beacon::encode(&self.beacon_key, port);
            for t in self.broadcast_targets() {
                let _ = sock.send_to(&pkt, SocketAddr::new(IpAddr::V4(t), self.cfg.beacon_port)).await;
            }
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                _ = tokio::time::sleep(BEACON_INTERVAL) => {}
            }
        }
    }

    async fn run_beacon_rx(self: Arc<Self>, sock: UdpSocket) {
        let mut buf = [0u8; 64];
        let mut cache: HashMap<[u8; 8], DeviceId> = HashMap::new();
        let mut cache_key = (u64::MAX, u64::MAX);
        loop {
            let r = tokio::select! {
                _ = self.cancel.cancelled() => break,
                r = sock.recv_from(&mut buf) => r,
            };
            let Ok((n, src)) = r else { continue };
            if let Some(pb) = PairBeacon::decode(&buf[..n]) {
                self.on_pair_beacon(pb, src);
                continue;
            }
            if !self.cfg.lan_beacon {
                continue;
            }
            let Some((h, port)) = beacon::decode(&buf[..n]) else { continue };
            let key = (beacon::current_bucket(), self.trust_gen.load(Ordering::SeqCst));
            if key != cache_key {
                cache.clear();
                let b = key.0;
                let t = self.trust.lock().expect("trust lock");
                for p in t.all() {
                    for bk in [b.saturating_sub(1), b, b + 1] {
                        cache.insert(beacon::hint(&p.beacon_key, bk), p.id);
                    }
                }
                cache_key = key;
            }
            let Some(&id) = cache.get(&h) else { continue }; // stranger or our own beacon
            let addr = SocketAddr::new(net::canonical(src.ip()), port);
            let wake = {
                let mut st = self.state.lock().expect("state lock");
                let fresh = !st.beacon_seen.get(&id).is_some_and(|(a, t)| *a == addr && t.elapsed() < BEACON_FRESH);
                st.beacon_seen.insert(id, (addr, Instant::now()));
                let need = st
                    .sessions
                    .get(&id)
                    .is_none_or(|l| l.handle.is_closed() || l.handle.meta.kind.priority() < TransportKind::Lan.priority());
                if need && fresh && let Some(ds) = st.dial.get_mut(&id) {
                    ds.reset();
                }
                need && fresh
            };
            if wake {
                tracing::debug!("beacon from {} at {addr}", id.short());
                self.dial_wake.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::FileSecretStore;
    use tokio::sync::mpsc;

    struct Collect(mpsc::UnboundedSender<Event>);
    impl EventSink for Collect {
        fn on_event(&self, e: Event) {
            let _ = self.0.send(e);
        }
    }

    async fn engine(dir: &std::path::Path, name: &str) -> (Engine, mpsc::UnboundedReceiver<Event>) {
        engine_with(dir, name, Vec::new()).await
    }

    async fn engine_with(
        dir: &std::path::Path,
        name: &str,
        plugins: Vec<Arc<dyn Plugin>>,
    ) -> (Engine, mpsc::UnboundedReceiver<Event>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut cfg = EngineConfig::new(dir.join(name), name);
        cfg.listen_port = 0;
        cfg.lan_beacon = false;
        // Private beacon port per engine: never hear other tests or a real daemon on 41716.
        cfg.beacon_port = 20000 + (rand::random::<u16>() % 40000);
        cfg.advertise_loopback = true;
        let secrets = Arc::new(FileSecretStore::new(dir.join(name).join("secrets")).unwrap());
        let e = Engine::with_plugins(cfg, secrets, Arc::new(Collect(tx)), plugins).unwrap();
        e.set_local_addrs(vec![LocalAddr { ip: "127.0.0.1".parse().unwrap(), prefix: 8 }]);
        e.start().await.unwrap();
        (e, rx)
    }

    async fn wait_for(rx: &mut mpsc::UnboundedReceiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let e = rx.recv().await.expect("sink open");
                if pred(&e) {
                    return e;
                }
            }
        })
        .await
        .expect("event in time")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pair_connect_ping_unpair() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut arx) = engine(dir.path(), "alpha").await;
        let (b, mut brx) = engine(dir.path(), "beta").await;

        let offer = a.start_pairing().unwrap();
        let info = b.join_pairing(&offer.uri).await.unwrap();
        assert_eq!(info.name, "alpha");
        wait_for(&mut arx, |e| matches!(e, Event::PairingSucceeded { name, .. } if name == "beta")).await;

        wait_for(&mut arx, |e| matches!(e, Event::PeerConnected { .. })).await;
        wait_for(&mut brx, |e| matches!(e, Event::PeerConnected { .. })).await;

        // Pairing offers are single use.
        assert!(b.join_pairing(&offer.uri).await.is_err());

        let a_id = a.device_id().to_hex();
        let b_id = b.device_id().to_hex();
        // Retry briefly: the session may be swapped by tie-breaking right after connecting.
        let mut sent = false;
        for _ in 0..20 {
            if b.send_ping(&a_id, Some("hello\nfrom beta")).await.is_ok() {
                sent = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(sent);
        let ev = wait_for(&mut arx, |e| matches!(e, Event::PingReceived { .. })).await;
        assert_eq!(
            ev,
            Event::PingReceived { peer_id: b_id.clone(), name: "beta".into(), message: Some("hello from beta".into()) }
        );

        assert_eq!(a.peers().len(), 1);
        a.unpair(&b_id).await.unwrap();
        wait_for(&mut brx, |e| matches!(e, Event::Unpaired { by_remote: true, .. })).await;
        assert!(a.peers().is_empty());
        assert!(b.peers().is_empty());
        a.stop();
        b.stop();
    }

    /// Answer every SAS prompt with `accept`, report codes, and forward all events.
    fn auto_confirm(
        e: Engine,
        mut rx: mpsc::UnboundedReceiver<Event>,
        accept: bool,
    ) -> (mpsc::UnboundedReceiver<String>, mpsc::UnboundedReceiver<Event>) {
        let (ctx, crx) = mpsc::unbounded_channel();
        let (etx, erx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if let Event::SasConfirmRequest { request_id, code, .. } = &ev {
                    let _ = ctx.send(code.clone());
                    e.confirm_sas(*request_id, accept).unwrap();
                }
                let _ = etx.send(ev);
            }
        });
        (crx, erx)
    }

    /// Make `b` see `a`'s nearby beacon (UDP broadcast is not reliable between two sockets
    /// bound to the same port on loopback, so inject it).
    fn inject_nearby(a: &Engine, b: &Engine) -> String {
        let offer = a.inner.state.lock().unwrap().nearby.as_ref().unwrap().offer_id;
        let port = a.local_info().listen_port;
        b.inner.on_pair_beacon(
            PairBeacon { offer_id: offer, port, name: "alpha".into() },
            "127.0.0.1:9".parse().unwrap(),
        );
        let devs = b.nearby_devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "alpha");
        devs[0].id.clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nearby_pairing_with_matching_codes() {
        let dir = tempfile::tempdir().unwrap();
        let (a, arx) = engine(dir.path(), "alpha").await;
        let (b, brx) = engine(dir.path(), "beta").await;
        a.start_nearby().unwrap();
        b.start_nearby().unwrap();
        let id = inject_nearby(&a, &b);
        let (mut acodes, mut aev) = auto_confirm(a.clone(), arx, true);
        let (mut bcodes, _bev) = auto_confirm(b.clone(), brx, true);

        let info = b.pair_nearby(&id).await.unwrap();
        assert_eq!(info.name, "alpha");
        let (ca, cb) = (acodes.recv().await.unwrap(), bcodes.recv().await.unwrap());
        assert_eq!(ca, cb, "both sides must display the same code");
        wait_for(&mut aev, |e| matches!(e, Event::PairingSucceeded { name, .. } if name == "beta")).await;
        wait_for(&mut aev, |e| matches!(e, Event::PeerConnected { .. })).await;
        assert_eq!(a.peers().len(), 1);
        assert_eq!(b.peers().len(), 1);
        // The window closes after a successful pairing.
        assert!(b.nearby_devices().is_empty());
        assert!(a.inner.state.lock().unwrap().nearby.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nearby_pairing_rejected_by_one_side_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (a, arx) = engine(dir.path(), "alpha").await;
        let (b, brx) = engine(dir.path(), "beta").await;
        a.start_nearby().unwrap();
        b.start_nearby().unwrap();
        let id = inject_nearby(&a, &b);
        let (_ac, _ae) = auto_confirm(a.clone(), arx, false); // alpha says "doesn't match"
        let (_bc, _be) = auto_confirm(b.clone(), brx, true);
        let err = b.pair_nearby(&id).await.unwrap_err();
        assert!(err.to_string().contains("rejected"), "{err}");
        assert!(a.peers().is_empty());
        assert!(b.peers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nearby_pairing_refused_when_menu_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _arx) = engine(dir.path(), "alpha").await;
        let (b, brx) = engine(dir.path(), "beta").await;
        a.start_nearby().unwrap();
        b.start_nearby().unwrap();
        let id = inject_nearby(&a, &b);
        a.stop_nearby(); // alpha closed its pairing menu
        let (_bc, _be) = auto_confirm(b.clone(), brx, true);
        assert!(b.pair_nearby(&id).await.is_err());
        assert!(a.peers().is_empty());
        assert!(b.peers().is_empty());
    }

    /// In-memory "radio": connect() makes a duplex pipe and hands the far end to the target
    /// engine's `bluetooth_incoming`, exactly as a host's L2CAP accept loop would.
    #[derive(Default)]
    struct FakeAir {
        engines: Mutex<HashMap<String, Engine>>,
    }

    struct FakeBt {
        me: String,
        air: Arc<FakeAir>,
        adv: Mutex<Option<AdvertSpec>>,
    }

    impl BluetoothPlatform for FakeBt {
        fn set_advertisement(&self, adv: Option<AdvertSpec>) {
            *self.adv.lock().unwrap() = adv;
        }
        fn set_fast_scan(&self, _fast: bool) {}
        fn connect(&self, address: String, psm: u16) -> crate::transport::BoxFuture<Result<BoxIo>> {
            let target = self.air.engines.lock().unwrap().get(&address).cloned();
            let me = self.me.clone();
            Box::pin(async move {
                let t = target.ok_or_else(|| Error::protocol("out of range"))?;
                if psm == 0 {
                    return Err(Error::protocol("not listening"));
                }
                let (a, b) = tokio::io::duplex(1 << 16);
                t.bluetooth_incoming(Box::new(b), &me);
                Ok(Box::new(a) as BoxIo)
            })
        }
    }

    /// Wait until `bt` advertises something matching `pred`, then let `to` "hear" it.
    async fn deliver_advert(bt: &FakeBt, to: &Engine, pred: impl Fn(&AdvertSpec) -> bool) {
        let spec = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(s) = bt.adv.lock().unwrap().clone().filter(&pred) {
                    return s;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("advert in time");
        to.bluetooth_advert_seen(&bt.me, &spec.service_data, spec.local_name.as_deref());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bluetooth_pair_connect_ping_then_promote_to_lan() {
        let dir = tempfile::tempdir().unwrap();
        let (a, arx) = engine(dir.path(), "alpha").await;
        let (b, brx) = engine(dir.path(), "beta").await;
        // No Wi-Fi at first: Bluetooth is the only path.
        a.set_local_addrs(vec![]);
        b.set_local_addrs(vec![]);
        let air = Arc::new(FakeAir::default());
        let abt = Arc::new(FakeBt { me: "AA:AA:AA:AA:AA:AA".into(), air: air.clone(), adv: Mutex::new(None) });
        let bbt = Arc::new(FakeBt { me: "BB:BB:BB:BB:BB:BB".into(), air: air.clone(), adv: Mutex::new(None) });
        air.engines.lock().unwrap().insert(abt.me.clone(), a.clone());
        air.engines.lock().unwrap().insert(bbt.me.clone(), b.clone());
        for (e, bt) in [(&a, &abt), (&b, &bbt)] {
            e.set_bluetooth(Some(bt.clone() as Arc<dyn BluetoothPlatform>));
            e.set_bluetooth_psm(Some(0x0081));
        }

        // Nearby pairing discovered over BLE: pairing advert carries the name.
        a.start_nearby().unwrap();
        b.start_nearby().unwrap();
        deliver_advert(&abt, &b, |s| s.local_name.is_some()).await;
        let devs = b.nearby_devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "alpha");
        assert!(devs[0].address.starts_with("Bluetooth"), "{:?}", devs[0]);
        let (_ac, mut aev) = auto_confirm(a.clone(), arx, true);
        let (_bc, mut bev) = auto_confirm(b.clone(), brx, true);
        b.pair_nearby(&devs[0].id).await.unwrap();
        wait_for(&mut aev, |e| matches!(e, Event::PairingSucceeded { .. })).await;

        // Back to presence adverts (no name). Hearing one makes beta connect over Bluetooth.
        deliver_advert(&abt, &b, |s| s.local_name.is_none()).await;
        wait_for(&mut bev, |e| matches!(e, Event::PeerConnected { transport, .. } if transport == "bluetooth")).await;
        let mut sent = false;
        for _ in 0..20 {
            if b.send_ping(&a.device_id().to_hex(), Some("over bt")).await.is_ok() {
                sent = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(sent);
        wait_for(&mut aev, |e| matches!(e, Event::PingReceived { message: Some(m), .. } if m == "over bt")).await;

        // Wi-Fi appears: endpoints are pushed over the Bluetooth session and the session is
        // promoted to the LAN without a disconnect event.
        b.set_local_addrs(vec![LocalAddr { ip: "127.0.0.1".parse().unwrap(), prefix: 8 }]);
        a.set_local_addrs(vec![LocalAddr { ip: "127.0.0.1".parse().unwrap(), prefix: 8 }]);
        let ev = wait_for(&mut bev, |e| {
            matches!(e, Event::PeerConnected { transport, .. } if transport == "lan")
                || matches!(e, Event::PeerDisconnected { .. })
        })
        .await;
        assert!(matches!(ev, Event::PeerConnected { .. }), "promotion must not look like a disconnect: {ev:?}");
        assert_eq!(b.peers()[0].transport.as_deref(), Some("lan"));

        // Beta's Wi-Fi drops. It must notice at once (not after the 50 s idle timeout) and
        // fall back to Bluetooth, which alpha must accept even if it still believes in LAN.
        deliver_advert(&abt, &b, |s| s.local_name.is_none()).await;
        let t0 = Instant::now();
        b.set_local_addrs(vec![]);
        wait_for(&mut bev, |e| matches!(e, Event::PeerConnected { transport, .. } if transport == "bluetooth")).await;
        assert!(t0.elapsed() < Duration::from_secs(10), "fallback took {:?}", t0.elapsed());
        assert_eq!(b.peers()[0].transport.as_deref(), Some("bluetooth"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stranger_presence_adverts_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _arx) = engine(dir.path(), "alpha").await;
        let fake = BleAdvert::Presence { hint: [7; 6], psm: 0x81 }.encode();
        a.bluetooth_advert_seen("CC:CC:CC:CC:CC:CC", &fake, None);
        a.bluetooth_advert_seen("CC:CC:CC:CC:CC:CC", b"garbage", Some("x"));
        assert!(a.inner.state.lock().unwrap().bt_seen.is_empty());
        assert!(a.nearby_devices().is_empty());
    }

    /// Records datagrams on channel 7; panics on the payload "boom".
    #[derive(Default)]
    struct DgramProbe {
        got: Mutex<Vec<Vec<u8>>>,
    }

    impl Plugin for DgramProbe {
        fn id(&self) -> &'static str {
            "test.dgram"
        }
        fn versions(&self) -> &'static [u32] {
            &[1]
        }
        fn direction(&self) -> crate::messages::Direction {
            crate::messages::Direction::Both
        }
        fn default_acl(&self) -> Acl {
            Acl { allow_send: true, allow_receive: true }
        }
        fn handle(&self, _: &PluginCtx, _: u32, _: &str, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn datagram_channel(&self) -> Option<u8> {
            Some(7)
        }
        fn handle_datagram(&self, _ctx: &PluginCtx, payload: &[u8]) {
            assert_ne!(payload, b"boom", "deliberate test panic");
            self.got.lock().unwrap().push(payload.to_vec());
        }
    }

    async fn wait_until(what: &str, f: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !f() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagrams_over_udp_and_plugin_fault_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Arc::new(DgramProbe::default());
        let (a, mut arx) = engine_with(dir.path(), "alpha", vec![probe.clone()]).await;
        let (b, mut brx) = engine_with(dir.path(), "beta", vec![Arc::new(DgramProbe::default())]).await;
        let offer = a.start_pairing().unwrap();
        b.join_pairing(&offer.uri).await.unwrap();
        wait_for(&mut brx, |e| matches!(e, Event::PeerConnected { .. })).await;
        let a_id = a.device_id();

        // The UDP key offer arrives just after the session is ready; until then frames may
        // go over the stream. Either way they must arrive.
        for i in 0..50u8 {
            let _ = b.send_datagram(&a_id, "test.dgram", &[i; 100]);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        wait_until("datagrams", || probe.got.lock().unwrap().len() >= 40).await;
        assert!(
            b.inner.state.lock().unwrap().sessions.values().any(|l| l.dgram_tx.is_some()),
            "LAN session should have a UDP datagram path"
        );

        // A panicking datagram handler faults only that plugin; the session survives.
        let _ = b.send_datagram(&a_id, "test.dgram", b"boom");
        wait_for(&mut arx, |e| matches!(e, Event::PluginFaulted { plugin_id, .. } if plugin_id == "test.dgram")).await;
        b.send_ping(&a_id.to_hex(), Some("still alive")).await.unwrap();
        wait_for(&mut arx, |e| matches!(e, Event::PingReceived { .. })).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagrams_over_bluetooth_stream() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Arc::new(DgramProbe::default());
        let (a, arx) = engine_with(dir.path(), "alpha", vec![probe.clone()]).await;
        let (b, brx) = engine_with(dir.path(), "beta", vec![Arc::new(DgramProbe::default())]).await;
        a.set_local_addrs(vec![]);
        b.set_local_addrs(vec![]);
        let air = Arc::new(FakeAir::default());
        let abt = Arc::new(FakeBt { me: "AA:AA:AA:AA:AA:AA".into(), air: air.clone(), adv: Mutex::new(None) });
        let bbt = Arc::new(FakeBt { me: "BB:BB:BB:BB:BB:BB".into(), air: air.clone(), adv: Mutex::new(None) });
        air.engines.lock().unwrap().insert(abt.me.clone(), a.clone());
        air.engines.lock().unwrap().insert(bbt.me.clone(), b.clone());
        for (e, bt) in [(&a, &abt), (&b, &bbt)] {
            e.set_bluetooth(Some(bt.clone() as Arc<dyn BluetoothPlatform>));
            e.set_bluetooth_psm(Some(0x0081));
        }
        a.start_nearby().unwrap();
        b.start_nearby().unwrap();
        deliver_advert(&abt, &b, |s| s.local_name.is_some()).await;
        let id = b.nearby_devices()[0].id.clone();
        let (_ac, _aev) = auto_confirm(a.clone(), arx, true);
        let (_bc, mut bev) = auto_confirm(b.clone(), brx, true);
        b.pair_nearby(&id).await.unwrap();
        deliver_advert(&abt, &b, |s| s.local_name.is_none()).await;
        wait_for(&mut bev, |e| matches!(e, Event::PeerConnected { transport, .. } if transport == "bluetooth")).await;
        let a_id = a.device_id();
        for i in 0..20u8 {
            let _ = b.send_datagram(&a_id, "test.dgram", &[i; 200]);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        wait_until("datagrams over bluetooth", || probe.got.lock().unwrap().len() >= 15).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn per_device_feature_switch_takes_effect_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let (a, mut arx) = engine(dir.path(), "alpha").await;
        let (b, mut brx) = engine(dir.path(), "beta").await;
        let offer = a.start_pairing().unwrap();
        b.join_pairing(&offer.uri).await.unwrap();
        wait_for(&mut brx, |e| matches!(e, Event::PeerConnected { .. })).await;
        let (a_id, b_id) = (a.device_id().to_hex(), b.device_id().to_hex());
        let has_ping = |e: &Engine| e.peers()[0].features.iter().any(|f| f == ping::ID);
        wait_until("ping negotiated", || has_ping(&b)).await;

        // Alpha switches pings off for beta: beta must stop seeing the feature at once.
        a.set_plugin_enabled(&b_id, ping::ID, false).unwrap();
        assert!(!a.plugin_settings(&b_id).unwrap().iter().find(|s| s.id == ping::ID).unwrap().enabled);
        wait_for(&mut brx, |e| matches!(e, Event::PeerUpdated { .. })).await;
        wait_until("feature removed on the other side", || !has_ping(&b)).await;
        assert!(b.send_ping(&a_id, Some("blocked")).await.is_err());
        assert!(!has_ping(&a));

        // The switch persists in the trust store.
        assert!(!a.inner.trust.lock().unwrap().get(&b.device_id()).unwrap().plugin_acls[ping::ID].allow_receive);

        // And back on.
        a.set_plugin_enabled(&b_id, ping::ID, true).unwrap();
        wait_until("feature restored", || has_ping(&b)).await;
        b.send_ping(&a_id, Some("allowed")).await.unwrap();
        wait_for(&mut arx, |e| matches!(e, Event::PingReceived { message: Some(m), .. } if m == "allowed")).await;
        assert!(a.set_plugin_enabled(&b_id, "no.such.feature", true).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wrong_token_does_not_pair() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _arx) = engine(dir.path(), "alpha").await;
        let (b, _brx) = engine(dir.path(), "beta").await;
        let offer = a.start_pairing().unwrap();
        let mut u = PairingUri::parse(&offer.uri).unwrap();
        u.token[0] ^= 1;
        assert!(b.join_pairing(&u.encode()).await.is_err());
        assert!(a.peers().is_empty());
        assert!(b.peers().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpaired_device_cannot_open_session() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _arx) = engine(dir.path(), "alpha").await;
        let mallory = Identity::generate().unwrap();
        let port = a.local_info().listen_port;
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let a_pub = *a.inner.identity.public_key();
        let r = noise::initiate(&mut s, wire::MODE_SESSION, &mallory, &a_pub, None).await;
        assert!(r.is_err(), "responder must not answer an untrusted initiator");
    }
}
