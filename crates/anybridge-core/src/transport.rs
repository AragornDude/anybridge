//! Transport abstraction: any reliable, ordered byte stream can carry a session.

use crate::ble::AdvertSpec;
use crate::error::Result;
use std::future::Future;
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};

/// A bidirectional byte stream (TCP socket, L2CAP channel, Unix socket bridged from Kotlin...).
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Io for T {}

pub type BoxIo = Box<dyn Io>;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Implemented by each host (BlueZ on Linux, Android's Bluetooth stack via FFI).
///
/// Inbound L2CAP connections, scan results and the local PSM are pushed into the engine with
/// `Engine::bluetooth_incoming`, `Engine::bluetooth_advert_seen` and `Engine::set_bluetooth_psm`.
pub trait BluetoothPlatform: Send + Sync {
    /// Replace the current BLE advertisement (`None` = stop advertising).
    fn set_advertisement(&self, adv: Option<AdvertSpec>);
    /// Scan aggressively (pairing menu open) or in low-power mode.
    fn set_fast_scan(&self, fast: bool);
    /// Open an L2CAP connection-oriented channel to `address` on `psm`.
    fn connect(&self, address: String, psm: u16) -> BoxFuture<Result<BoxIo>>;
}
