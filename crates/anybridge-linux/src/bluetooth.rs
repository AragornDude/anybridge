//! BlueZ backend: BLE advertising and scanning, plus an L2CAP CoC server and client.
//!
//! Connections use LE L2CAP connection-oriented channels at the lowest security level (no
//! Bluetooth pairing/bonding): every byte is protected by the Noise session above, so the
//! OS-level pairing dialog is neither needed nor shown.

use anybridge_core::ble::{AdvertSpec, SERVICE_UUID};
use anybridge_core::transport::BoxFuture;
use anybridge_core::{BluetoothPlatform, BoxIo, Engine};
use anyhow::{Context, Result, bail};
use bluer::adv::{Advertisement, AdvertisementHandle, Type as AdvType};
use bluer::l2cap::{SocketAddr, Stream, StreamListener};
use bluer::{Adapter, AdapterEvent, AdapterProperty, Address, AddressType, DiscoveryFilter, DiscoveryTransport, Uuid};
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const RETRY: Duration = Duration::from_secs(15);
/// Report each device to the engine at most this often.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// Keep Bluetooth running for the life of the daemon, recovering from bluetoothd restarts,
/// adapter power changes and suspend. `wake` cuts a retry wait short (Bluetooth switched on).
pub async fn run(engine: Engine, wake: Arc<tokio::sync::Notify>) {
    let mut last_err = String::new();
    loop {
        match run_once(&engine).await {
            Ok(()) => {}
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != last_err {
                    tracing::warn!("Bluetooth unavailable: {msg} (retrying every {}s)", RETRY.as_secs());
                    last_err = msg;
                }
            }
        }
        engine.set_bluetooth(None);
        tokio::select! {
            _ = tokio::time::sleep(RETRY) => {}
            _ = wake.notified() => {}
        }
    }
}

async fn run_once(engine: &Engine) -> Result<()> {
    let session = bluer::Session::new().await.context("cannot reach bluetoothd")?;
    let adapter = session.default_adapter().await.context("no Bluetooth adapter")?;
    if !adapter.is_powered().await? {
        bail!("adapter {} is powered off", adapter.name());
    }
    let uuid = Uuid::from_str(SERVICE_UUID).expect("valid uuid");

    let listener = StreamListener::bind(SocketAddr::new(Address::any(), AddressType::LePublic, 0))
        .await
        .context("cannot open L2CAP listener")?;
    let psm = listener.as_ref().local_addr()?.psm;

    let platform = Arc::new(LinuxBt::new(adapter.clone(), uuid));
    engine.set_bluetooth(Some(platform.clone() as Arc<dyn BluetoothPlatform>));
    engine.set_bluetooth_psm(Some(psm));
    let own = adapter.address().await?;
    let own_type = adapter.address_type().await.unwrap_or(AddressType::LePublic);
    tracing::info!("Bluetooth ready on {own} ({own_type:?}), L2CAP PSM {psm:#06x}");
    if own_type == AddressType::LePublic {
        tracing::info!(
            "tip: set `Privacy = device` in /etc/bluetooth/main.conf so BLE adverts use rotating addresses"
        );
    }

    adapter
        .set_discovery_filter(DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: true,
            ..Default::default()
        })
        .await?;
    let mut discovery = adapter.discover_devices_with_changes().await?;
    let mut adapter_events = adapter.events().await?;
    let mut last_report: HashMap<Address, Instant> = HashMap::new();

    loop {
        tokio::select! {
            acc = listener.accept() => {
                let (stream, sa) = acc.context("L2CAP accept failed")?;
                tracing::debug!("L2CAP connection from {}", sa.addr);
                engine.bluetooth_incoming(Box::new(stream), &sa.addr.to_string());
            }
            ev = discovery.next() => {
                let Some(ev) = ev else { bail!("discovery ended") };
                if let AdapterEvent::DeviceAdded(addr) = ev {
                    if last_report.get(&addr).is_some_and(|t| t.elapsed() < REPORT_INTERVAL) {
                        continue;
                    }
                    if let Err(e) = report_device(engine, &adapter, &platform, uuid, addr).await {
                        tracing::trace!("reading {addr}: {e}");
                    }
                    last_report.insert(addr, Instant::now());
                    if last_report.len() > 4096 {
                        last_report.retain(|_, t| t.elapsed() < Duration::from_secs(60));
                    }
                }
            }
            ev = adapter_events.next() => {
                if let Some(AdapterEvent::PropertyChanged(AdapterProperty::Powered(false))) = ev {
                    bail!("adapter was powered off");
                }
            }
        }
    }
}

async fn report_device(engine: &Engine, adapter: &Adapter, platform: &LinuxBt, uuid: Uuid, addr: Address) -> Result<()> {
    let dev = adapter.device(addr)?;
    let Some(data) = dev.service_data().await?.and_then(|mut m| m.remove(&uuid)) else { return Ok(()) };
    // Cached devices keep stale service data; only trust ones heard recently (RSSI present).
    if dev.rssi().await?.is_none() {
        return Ok(());
    }
    let addr_type = dev.address_type().await.unwrap_or(AddressType::LeRandom);
    platform.addr_types.lock().expect("lock").insert(addr.to_string(), addr_type);
    let name = dev.name().await.ok().flatten();
    engine.bluetooth_advert_seen(&addr.to_string(), &data, name.as_deref());
    Ok(())
}

struct LinuxBt {
    adv_tx: mpsc::UnboundedSender<Option<AdvertSpec>>,
    addr_types: Mutex<HashMap<String, AddressType>>,
}

impl LinuxBt {
    fn new(adapter: Adapter, uuid: Uuid) -> Self {
        let (adv_tx, mut rx) = mpsc::unbounded_channel::<Option<AdvertSpec>>();
        // Serialize advertisement changes; the handle unregisters on drop.
        tokio::spawn(async move {
            let mut handle: Option<AdvertisementHandle> = None;
            while let Some(spec) = rx.recv().await {
                handle = None;
                let Some(spec) = spec else { continue };
                let adv = Advertisement {
                    advertisement_type: AdvType::Peripheral,
                    service_data: BTreeMap::from([(uuid, spec.service_data)]),
                    local_name: spec.local_name,
                    discoverable: Some(true),
                    ..Default::default()
                };
                match adapter.advertise(adv).await {
                    Ok(h) => handle = Some(h),
                    Err(e) => tracing::warn!("cannot start BLE advertising: {e}"),
                }
            }
            drop(handle);
        });
        LinuxBt { adv_tx, addr_types: Mutex::new(HashMap::new()) }
    }
}

impl BluetoothPlatform for LinuxBt {
    fn set_advertisement(&self, adv: Option<AdvertSpec>) {
        let _ = self.adv_tx.send(adv);
    }

    fn set_fast_scan(&self, _fast: bool) {
        // BlueZ discovery is continuous already.
    }

    fn connect(&self, address: String, psm: u16) -> BoxFuture<anybridge_core::Result<BoxIo>> {
        let addr_type = self.addr_types.lock().expect("lock").get(&address).copied().unwrap_or(AddressType::LeRandom);
        Box::pin(async move {
            let addr = Address::from_str(&address)
                .map_err(|_| anybridge_core::Error::Invalid(format!("bad Bluetooth address {address}")))?;
            let stream = Stream::connect(SocketAddr::new(addr, addr_type, psm)).await?;
            Ok(Box::new(stream) as BoxIo)
        })
    }
}
