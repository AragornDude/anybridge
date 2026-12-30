//! anybridge-core: identity, Noise handshakes, framing, sessions, discovery and the plugin bus.
//!
//! Everything in here is platform-neutral. Hosts (the Linux daemon, the Android FFI layer)
//! inject storage for secrets, the list of local addresses, and receive [`Event`]s.

pub mod beacon;
pub mod ble;
pub mod datagram;
pub mod engine;
pub mod error;
pub mod identity;
pub mod messages;
pub mod net;
pub mod noise;
pub mod pairing;
pub mod plugins;
pub mod sas;
pub mod session;
pub mod storage;
pub mod transport;
pub mod trust;
pub mod wire;

pub use engine::{Engine, EngineConfig, Event, EventSink, LocalInfo, NearbyDevice, PairingOfferInfo, PeerInfo, PluginSetting};
pub use error::{Error, Result};
pub use identity::{DeviceId, Identity};
pub use net::{LocalAddr, TransportKind};
pub use storage::{FileSecretStore, SecretStore};
pub use transport::{BluetoothPlatform, BoxIo, Io};
pub use ble::AdvertSpec;

/// Default TCP port for sessions and pairing.
pub const DEFAULT_LISTEN_PORT: u16 = 41717;
/// Default UDP port for LAN presence beacons.
pub const DEFAULT_BEACON_PORT: u16 = 41716;
