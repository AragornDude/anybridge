//! UniFFI bindings exposing anybridge-core to Kotlin (Android).
//!
//! The boundary is deliberately coarse: lifecycle calls, a handful of commands, and one
//! event callback. All networking runs on a Rust-owned tokio runtime.

use anybridge_core::transport::BoxFuture;
use anybridge_core::{self as core, AdvertSpec, BluetoothPlatform, BoxIo, Engine, EngineConfig, Event, LocalAddr};
use std::net::IpAddr;
use std::sync::{Arc, Once};
use zeroize::Zeroizing;

uniffi::setup_scaffolding!();

mod audio;
mod files;
pub use audio::{AudioHost, AudioStats};
pub use files::{FileError, FileHost, IncomingFile, Transfer};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum BridgeError {
    #[error("{msg}")]
    Failed { msg: String },
}

impl From<core::Error> for BridgeError {
    fn from(e: core::Error) -> Self {
        BridgeError::Failed { msg: e.to_string() }
    }
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SecretError {
    #[error("{msg}")]
    Failed { msg: String },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for SecretError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        SecretError::Failed { msg: e.reason }
    }
}

/// Implemented in Kotlin: persists small secrets, wrapped with an Android Keystore key.
/// `load` must return `None` only when the secret truly does not exist; any other failure
/// must be an error, otherwise the core would mint a new identity and lose every pairing.
#[uniffi::export(with_foreign)]
pub trait SecretStorage: Send + Sync {
    fn load(&self, name: String) -> Result<Option<Vec<u8>>, SecretError>;
    fn store(&self, name: String, data: Vec<u8>) -> Result<(), SecretError>;
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum BtError {
    #[error("{msg}")]
    Failed { msg: String },
}

impl From<uniffi::UnexpectedUniFFICallbackError> for BtError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        BtError::Failed { msg: e.reason }
    }
}

/// Implemented in Kotlin on top of Android's Bluetooth LE APIs.
///
/// L2CAP sockets are handed across as file descriptors of a Unix socket pair that Kotlin
/// pumps to and from the `BluetoothSocket`, so Rust sees an ordinary byte stream.
#[uniffi::export(with_foreign)]
pub trait BluetoothHost: Send + Sync {
    /// Replace the BLE advertisement. `service_data == None` means stop advertising.
    fn set_advertisement(&self, service_data: Option<Vec<u8>>, include_name: bool);
    fn set_fast_scan(&self, fast: bool);
    /// Blocking: open an insecure L2CAP CoC and return the Rust end of a socket pair.
    fn connect(&self, address: String, psm: u16) -> Result<i32, BtError>;
}

/// Implemented in Kotlin: receives engine events (called from Rust threads).
#[uniffi::export(with_foreign)]
pub trait BridgeListener: Send + Sync {
    fn on_event(&self, event: BridgeEvent);
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum BridgeEvent {
    PeerConnected { peer_id: String, name: String, transport: String, address: String },
    PeerDisconnected { peer_id: String, name: String },
    PairingSucceeded { peer_id: String, name: String },
    PairingFailed { reason: String },
    PairingExpired,
    Unpaired { peer_id: String, name: String, by_remote: bool },
    PingReceived { peer_id: String, name: String, message: Option<String> },
    PluginFaulted { plugin_id: String, reason: String },
    NearbyChanged,
    NearbyEnded,
    SasConfirmRequest { request_id: u64, name: String, code: String },
    SasDismissed { request_id: u64 },
    PeerUpdated { peer_id: String },
}

impl From<Event> for BridgeEvent {
    fn from(e: Event) -> Self {
        match e {
            Event::PeerConnected { peer_id, name, transport, address } => {
                BridgeEvent::PeerConnected { peer_id, name, transport, address }
            }
            Event::PeerDisconnected { peer_id, name } => BridgeEvent::PeerDisconnected { peer_id, name },
            Event::PairingSucceeded { peer_id, name } => BridgeEvent::PairingSucceeded { peer_id, name },
            Event::PairingFailed { reason } => BridgeEvent::PairingFailed { reason },
            Event::PairingExpired => BridgeEvent::PairingExpired,
            Event::Unpaired { peer_id, name, by_remote } => BridgeEvent::Unpaired { peer_id, name, by_remote },
            Event::PingReceived { peer_id, name, message } => BridgeEvent::PingReceived { peer_id, name, message },
            Event::PluginFaulted { plugin_id, reason } => BridgeEvent::PluginFaulted { plugin_id, reason },
            Event::NearbyChanged => BridgeEvent::NearbyChanged,
            Event::NearbyEnded => BridgeEvent::NearbyEnded,
            Event::SasConfirmRequest { request_id, name, code } => BridgeEvent::SasConfirmRequest { request_id, name, code },
            Event::SasDismissed { request_id } => BridgeEvent::SasDismissed { request_id },
            Event::PeerUpdated { peer_id } => BridgeEvent::PeerUpdated { peer_id },
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Peer {
    pub peer_id: String,
    pub name: String,
    pub connected: bool,
    pub transport: Option<String>,
    pub address: Option<String>,
    pub paired_at: u64,
    pub features: Vec<String>,
}

impl From<core::PeerInfo> for Peer {
    fn from(p: core::PeerInfo) -> Self {
        Peer {
            peer_id: p.peer_id,
            name: p.name,
            connected: p.connected,
            transport: p.transport,
            address: p.address,
            paired_at: p.paired_at,
            features: p.features,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct LocalDevice {
    pub device_id: String,
    pub name: String,
    pub listen_port: u16,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PairingOffer {
    pub uri: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PluginSetting {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NearbyDevice {
    pub id: String,
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NetAddr {
    pub ip: String,
    pub prefix: u8,
}

struct ForeignSecrets(Arc<dyn SecretStorage>);

impl core::SecretStore for ForeignSecrets {
    fn load(&self, name: &str) -> core::Result<Option<Zeroizing<Vec<u8>>>> {
        self.0
            .load(name.to_string())
            .map(|o| o.map(Zeroizing::new))
            .map_err(|e| core::Error::Storage(format!("loading {name}: {e}")))
    }
    fn store(&self, name: &str, data: &[u8]) -> core::Result<()> {
        self.0
            .store(name.to_string(), data.to_vec())
            .map_err(|e| core::Error::Storage(format!("storing {name}: {e}")))
    }
}

struct AndroidBt(Arc<dyn BluetoothHost>);

impl BluetoothPlatform for AndroidBt {
    fn set_advertisement(&self, adv: Option<AdvertSpec>) {
        match adv {
            Some(a) => self.0.set_advertisement(Some(a.service_data), a.local_name.is_some()),
            None => self.0.set_advertisement(None, false),
        }
    }

    fn set_fast_scan(&self, fast: bool) {
        self.0.set_fast_scan(fast);
    }

    fn connect(&self, address: String, psm: u16) -> BoxFuture<core::Result<BoxIo>> {
        let host = self.0.clone();
        Box::pin(async move {
            let fd = tokio::task::spawn_blocking(move || host.connect(address, psm))
                .await
                .map_err(|e| core::Error::protocol(e.to_string()))?
                .map_err(|e| core::Error::protocol(format!("Bluetooth connect failed: {e}")))?;
            fd_stream(fd)
        })
    }
}

/// Take ownership of a Unix socket fd from Kotlin and wrap it as a tokio stream.
/// Must be called inside the runtime.
fn fd_stream(fd: i32) -> core::Result<BoxIo> {
    use std::os::fd::FromRawFd;
    if fd < 0 {
        return Err(core::Error::Invalid("bad file descriptor".into()));
    }
    // SAFETY: Kotlin detached this fd from its ParcelFileDescriptor and transfers ownership.
    let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    std_stream.set_nonblocking(true)?;
    Ok(Box::new(tokio::net::UnixStream::from_std(std_stream)?))
}

struct ForeignSink(Arc<dyn BridgeListener>);

impl core::EventSink for ForeignSink {
    fn on_event(&self, event: Event) {
        self.0.on_event(event.into());
    }
}

fn init_logging() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "android")]
        android_logger::init_once(
            android_logger::Config::default().with_tag("anybridge").with_max_level(log::LevelFilter::Info),
        );
    });
}

#[derive(uniffi::Object)]
pub struct Bridge {
    rt: tokio::runtime::Runtime,
    engine: Engine,
    audio: Arc<audio::AudioPlayer>,
    files: anybridge_files::FilesPlugin,
    file_host: Arc<files::HostSlot>,
}

#[uniffi::export]
impl Bridge {
    #[uniffi::constructor]
    pub fn new(
        data_dir: String,
        device_name: String,
        secrets: Arc<dyn SecretStorage>,
        listener: Arc<dyn BridgeListener>,
    ) -> Result<Arc<Self>, BridgeError> {
        init_logging();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("anybridge")
            .enable_all()
            .build()
            .map_err(|e| BridgeError::Failed { msg: e.to_string() })?;
        let cfg = EngineConfig::new(data_dir, device_name);
        let audio = audio::AudioPlayer::new();
        let file_host = Arc::new(files::HostSlot::default());
        let files = anybridge_files::FilesPlugin::new(file_host.clone(), file_host.clone());
        let _g = rt.enter();
        let engine = Engine::with_plugins(
            cfg,
            Arc::new(ForeignSecrets(secrets)),
            Arc::new(ForeignSink(listener)),
            vec![audio.clone() as Arc<dyn core::plugins::Plugin>, Arc::new(files.clone())],
        )?;
        drop(_g);
        Ok(Arc::new(Bridge { rt, engine, audio, files, file_host }))
    }

    pub fn start(&self) -> Result<(), BridgeError> {
        Ok(self.rt.block_on(self.engine.start())?)
    }

    pub fn stop(&self) {
        self.engine.stop();
    }

    pub fn local_device(&self) -> LocalDevice {
        let l = self.engine.local_info();
        LocalDevice { device_id: l.device_id, name: l.name, listen_port: l.listen_port }
    }

    pub fn peers(&self) -> Vec<Peer> {
        self.engine.peers().into_iter().map(Into::into).collect()
    }

    /// Call whenever Android's LinkProperties change. Unparseable entries are ignored.
    pub fn set_local_addresses(&self, addrs: Vec<NetAddr>) {
        let addrs = addrs
            .into_iter()
            .filter_map(|a| a.ip.parse::<IpAddr>().ok().map(|ip| LocalAddr { ip, prefix: a.prefix }))
            .collect();
        let _g = self.rt.enter();
        self.engine.set_local_addrs(addrs);
    }

    pub fn network_changed(&self) {
        let _g = self.rt.enter();
        self.engine.network_changed();
    }

    pub fn start_pairing(&self) -> Result<PairingOffer, BridgeError> {
        let _g = self.rt.enter();
        let o = self.engine.start_pairing()?;
        Ok(PairingOffer { uri: o.uri, expires_in_secs: o.expires_in_secs })
    }

    pub fn cancel_pairing(&self) {
        self.engine.cancel_pairing();
    }

    /// Blocking (up to ~15 s per address). Call from a background thread.
    pub fn join_pairing(&self, uri: String) -> Result<Peer, BridgeError> {
        Ok(self.rt.block_on(self.engine.join_pairing(&uri))?.into())
    }

    /// Open the 120 s nearby-pairing window. Returns its length in seconds.
    pub fn start_nearby(&self) -> Result<u64, BridgeError> {
        let _g = self.rt.enter();
        Ok(self.engine.start_nearby()?)
    }

    pub fn stop_nearby(&self) {
        self.engine.stop_nearby();
    }

    pub fn nearby_devices(&self) -> Vec<NearbyDevice> {
        self.engine
            .nearby_devices()
            .into_iter()
            .map(|d| NearbyDevice { id: d.id, name: d.name, address: d.address })
            .collect()
    }

    /// Blocking until both users confirm the code (up to ~2 min). Call from a background thread.
    pub fn pair_nearby(&self, id: String) -> Result<Peer, BridgeError> {
        Ok(self.rt.block_on(self.engine.pair_nearby(&id))?.into())
    }

    pub fn confirm_sas(&self, request_id: u64, accept: bool) -> Result<(), BridgeError> {
        Ok(self.engine.confirm_sas(request_id, accept)?)
    }

    /// Per-device feature switches ("core.audio", "core.ping", ...).
    pub fn plugin_settings(&self, peer_id: String) -> Result<Vec<PluginSetting>, BridgeError> {
        Ok(self
            .engine
            .plugin_settings(&peer_id)?
            .into_iter()
            .map(|s| PluginSetting { id: s.id, enabled: s.enabled })
            .collect())
    }

    pub fn set_plugin_enabled(&self, peer_id: String, plugin_id: String, enabled: bool) -> Result<(), BridgeError> {
        let _g = self.rt.enter();
        self.engine.set_plugin_enabled(&peer_id, &plugin_id, enabled)?;
        if !enabled && plugin_id == anybridge_audio::PLUGIN_ID {
            self.audio.stop_if_from(&core::DeviceId::from_hex(&peer_id)?);
        }
        Ok(())
    }

    /// Receive playback start/stop notifications (Wi-Fi lock, media notification).
    pub fn set_audio_host(&self, host: Option<Arc<dyn AudioHost>>) {
        self.audio.set_host(host);
    }

    /// Silence incoming audio (e.g. during a phone call) without dropping the stream.
    pub fn set_audio_muted(&self, muted: bool) {
        self.audio.set_muted(muted);
    }

    pub fn audio_stats(&self) -> AudioStats {
        self.audio.stats()
    }

    /// Attach Android's Bluetooth implementation (or detach it with `None`).
    pub fn set_bluetooth_host(&self, host: Option<Arc<dyn BluetoothHost>>) {
        let _g = self.rt.enter();
        self.engine.set_bluetooth(host.map(|h| Arc::new(AndroidBt(h)) as Arc<dyn BluetoothPlatform>));
    }

    pub fn set_bluetooth_psm(&self, psm: Option<u16>) {
        self.engine.set_bluetooth_psm(psm);
    }

    /// A scan result carrying our service data.
    pub fn bluetooth_advert_seen(&self, address: String, service_data: Vec<u8>, name: Option<String>) {
        let _g = self.rt.enter();
        self.engine.bluetooth_advert_seen(&address, &service_data, name.as_deref());
    }

    /// An accepted L2CAP connection, bridged to a Unix socket; Rust takes ownership of `fd`.
    pub fn bluetooth_incoming(&self, fd: i32, address: String) -> Result<(), BridgeError> {
        let _g = self.rt.enter();
        let stream = fd_stream(fd)?;
        self.engine.bluetooth_incoming(stream, &address);
        Ok(())
    }

    /// Where received files go and who hears about transfer progress.
    pub fn set_file_host(&self, host: Option<Arc<dyn FileHost>>) {
        self.file_host.set(host);
    }

    /// Queue a file for sending. Rust takes ownership of `fd` (opened for reading; must be a
    /// regular, seekable file). Returns the transfer id.
    pub fn send_file(&self, peer_id: String, name: String, fd: i32) -> Result<u64, BridgeError> {
        let _g = self.rt.enter();
        let file = files::file_from_fd(fd).map_err(|e| BridgeError::Failed { msg: e.to_string() })?;
        let peer = core::DeviceId::from_hex(&peer_id)?;
        Ok(self.files.send_file(peer, &name, file)?)
    }

    pub fn cancel_transfer(&self, id: u64) -> bool {
        let _g = self.rt.enter();
        self.files.cancel(id)
    }

    /// Active transfers first, then recent finished ones.
    pub fn transfers(&self) -> Vec<Transfer> {
        self.files.transfers().into_iter().map(Into::into).collect()
    }

    pub fn clear_finished_transfers(&self) {
        self.files.clear_finished();
    }

    /// Blocking (up to ~5 s). Call from a background thread.
    pub fn send_ping(&self, peer_id: String, message: Option<String>) -> Result<(), BridgeError> {
        Ok(self.rt.block_on(self.engine.send_ping(&peer_id, message.as_deref()))?)
    }

    /// Blocking (up to ~5 s). Call from a background thread.
    pub fn unpair(&self, peer_id: String) -> Result<(), BridgeError> {
        Ok(self.rt.block_on(self.engine.unpair(&peer_id))?)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.engine.stop();
    }
}
