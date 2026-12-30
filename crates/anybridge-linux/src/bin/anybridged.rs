//! anybridged: the per-user background daemon.

use anybridge_core::{DeviceId, Engine, EngineConfig, Event, EventSink, FileSecretStore, LocalAddr, PeerInfo};
use anybridge_files::dirstore::DirStore;
use anybridge_files::{FilesPlugin, TransferInfo, TransferObserver, TransferState};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use anybridge_linux::ipc::{MAX_LINE, Request, Response};
use anybridge_linux::paths;
use anybridge_linux::radios::{self, Radio, RadioState, Radios};
use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

#[derive(Parser, Debug)]
#[command(name = "anybridged", version, about = "anybridge background daemon")]
struct Args {
    /// Config file (default: ~/.config/anybridge/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Data directory holding keys and the trust store (default: ~/.local/share/anybridge)
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// IPC socket path (default: $XDG_RUNTIME_DIR/anybridge/anybridged.sock)
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    beacon_port: Option<u16>,
    #[arg(long)]
    name: Option<String>,
    /// Disable LAN beacons
    #[arg(long)]
    no_beacon: bool,
    /// Treat loopback as LAN (testing two daemons on one machine)
    #[arg(long, hide = true)]
    loopback: bool,
    /// Do not show desktop notifications
    #[arg(long)]
    no_notify: bool,
    /// Disable Bluetooth (BLE discovery and L2CAP connections)
    #[arg(long)]
    no_bluetooth: bool,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, deny_unknown_fields)]
struct Config {
    device_name: Option<String>,
    listen_port: Option<u16>,
    beacon_port: Option<u16>,
    lan_beacon: Option<bool>,
    bluetooth: Option<bool>,
    /// Where received files are saved (default: the XDG download directory).
    download_dir: Option<PathBuf>,
}

/// Things worth a desktop notification.
enum Notice {
    Event(Event),
    Transfer(TransferInfo),
}

/// Engine events go to IPC watchers (as JSON) and to the notifier.
struct Sink {
    events: broadcast::Sender<serde_json::Value>,
    notify: Option<mpsc::UnboundedSender<Notice>>,
}

impl EventSink for Sink {
    fn on_event(&self, event: Event) {
        if let Ok(v) = serde_json::to_value(&event) {
            let _ = self.events.send(v);
        }
        if let Some(n) = &self.notify {
            let _ = n.send(Notice::Event(event));
        }
    }
}

struct TransferSink {
    events: broadcast::Sender<serde_json::Value>,
    notify: Option<mpsc::UnboundedSender<Notice>>,
}

impl TransferObserver for TransferSink {
    fn on_transfer(&self, t: &TransferInfo) {
        let _ = self.events.send(serde_json::json!({ "event": "transfer", "transfer": t }));
        if t.state.is_finished()
            && let Some(n) = &self.notify
        {
            let _ = n.send(Notice::Transfer(t.clone()));
        }
    }
}

/// Everything an IPC request may touch.
#[derive(Clone)]
struct Daemon {
    engine: Engine,
    files: FilesPlugin,
    store: Arc<DirStore>,
    config_path: PathBuf,
    radios: Arc<std::sync::Mutex<Radios>>,
    bt_wake: Arc<tokio::sync::Notify>,
}

fn default_download_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(|d| d.to_path_buf()).or_else(|| Some(u.home_dir().join("Downloads"))))
        .unwrap_or_else(|| PathBuf::from("Downloads"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,zbus=warn".into()),
        )
        .init();
    let args = Args::parse();
    // Everything we create (sockets, keys) must be private.
    unsafe { libc::umask(0o077) };

    let config_path = match &args.config {
        Some(p) => p.clone(),
        None => paths::config_file()?,
    };
    let config: Config = match std::fs::read_to_string(&config_path) {
        Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", config_path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => return Err(e).context(format!("reading {}", config_path.display())),
    };

    let data_dir = match &args.data_dir {
        Some(p) => p.clone(),
        None => paths::data_dir()?,
    };
    let name = args
        .name
        .clone()
        .or(config.device_name.clone())
        .unwrap_or_else(|| hostname::get().map(|h| h.to_string_lossy().into_owned()).unwrap_or_else(|_| "Linux".into()));
    let mut cfg = EngineConfig::new(&data_dir, name);
    if let Some(p) = args.port.or(config.listen_port) {
        cfg.listen_port = p;
    }
    if let Some(p) = args.beacon_port.or(config.beacon_port) {
        cfg.beacon_port = p;
    }
    cfg.lan_beacon = !args.no_beacon && config.lan_beacon.unwrap_or(true);
    cfg.advertise_loopback = args.loopback;

    let (events, _) = broadcast::channel(1024);
    let notify = if args.no_notify {
        None
    } else {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(notifier(rx));
        Some(tx)
    };
    let secrets = Arc::new(FileSecretStore::new(data_dir.join("secrets"))?);
    // Audio is produced by the separate `anybridge-audio` helper; the daemon only advertises
    // the capability and relays its datagrams.
    let audio = Arc::new(anybridge_core::plugins::Capability {
        id: anybridge_audio::PLUGIN_ID,
        versions: &[anybridge_audio::PLUGIN_VERSION],
        direction: anybridge_core::messages::Direction::SendOnly,
        acl: anybridge_core::trust::Acl { allow_send: true, allow_receive: false },
        channel: Some(anybridge_core::datagram::CHANNEL_AUDIO),
    });
    let download_dir = config.download_dir.clone().unwrap_or_else(default_download_dir);
    tracing::info!("received files go to {}", download_dir.display());
    let store = Arc::new(DirStore::new(download_dir));
    let files = FilesPlugin::new(store.clone(), Arc::new(TransferSink { events: events.clone(), notify: notify.clone() }));
    let engine = Engine::with_plugins(
        cfg,
        secrets,
        Arc::new(Sink { events: events.clone(), notify }),
        vec![audio, Arc::new(files.clone())],
    )?;
    engine.set_local_addrs(local_addrs());
    engine.start().await?;
    tokio::spawn(watch_network(engine.clone()));
    let use_bluetooth = !args.no_bluetooth && config.bluetooth.unwrap_or(true);
    let bt_wake = Arc::new(tokio::sync::Notify::new());
    if use_bluetooth {
        tokio::spawn(anybridge_linux::bluetooth::run(engine.clone(), bt_wake.clone()));
    }
    let mut monitor = radios::Monitor::new(use_bluetooth);
    let radio_state = Arc::new(std::sync::Mutex::new(monitor.read().await));
    tokio::spawn(watch_radios(monitor, radio_state.clone(), events.clone(), bt_wake.clone()));

    let socket = match &args.socket {
        Some(p) => p.clone(),
        None => paths::socket_path()?,
    };
    let listener = bind_ipc(&socket)?;
    tracing::info!("IPC socket at {}", socket.display());

    let daemon = Daemon { engine: engine.clone(), files, store, config_path, radios: radio_state, bt_wake };
    let ipc = tokio::spawn(serve_ipc(listener, daemon, events));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        r = ipc => { r??; }
    }
    tracing::info!("shutting down");
    engine.stop();
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

fn local_addrs() -> Vec<LocalAddr> {
    // Container/VM bridges are never reachable from other devices; don't advertise them.
    const VIRTUAL_PREFIXES: &[&str] = &["docker", "veth", "br-", "virbr", "podman", "cni", "flannel", "vnet"];
    let Ok(ifs) = if_addrs::get_if_addrs() else { return Vec::new() };
    ifs.into_iter()
        .filter(|i| !VIRTUAL_PREFIXES.iter().any(|p| i.name.starts_with(p)))
        .map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => LocalAddr { ip: a.ip.into(), prefix: a.prefixlen },
            if_addrs::IfAddr::V6(a) => LocalAddr { ip: a.ip.into(), prefix: a.prefixlen },
        })
        .collect()
}

/// Poll interface addresses, and detect suspend/resume by wall-clock jumps.
async fn watch_network(engine: Engine) {
    const TICK: Duration = Duration::from_secs(5);
    loop {
        let (wall, mono) = (SystemTime::now(), Instant::now());
        tokio::time::sleep(TICK).await;
        engine.set_local_addrs(local_addrs());
        let wall_elapsed = SystemTime::now().duration_since(wall).unwrap_or_default();
        if wall_elapsed > mono.elapsed() + Duration::from_secs(10) {
            tracing::info!("resume from suspend detected");
            engine.network_changed();
        }
    }
}

/// Poll radio state; tell IPC watchers when it changes, and wake the Bluetooth loop when
/// Bluetooth comes on (whoever switched it on).
async fn watch_radios(
    mut monitor: radios::Monitor,
    state: Arc<std::sync::Mutex<Radios>>,
    events: broadcast::Sender<serde_json::Value>,
    bt_wake: Arc<tokio::sync::Notify>,
) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let now = monitor.read().await;
        let before = std::mem::replace(&mut *state.lock().expect("radios lock"), now);
        if now != before {
            tracing::info!("radios: Wi-Fi {:?}, Bluetooth {:?}", now.wifi, now.bluetooth);
            if now.bluetooth == RadioState::On && before.bluetooth != RadioState::On {
                bt_wake.notify_one();
            }
            let _ = events.send(radios_event(now));
        }
    }
}

fn radios_event(r: Radios) -> serde_json::Value {
    serde_json::json!({ "event": "radios", "wifi": r.wifi, "bluetooth": r.bluetooth })
}

fn bind_ipc(path: &Path) -> Result<UnixListener> {
    let dir = path.parent().context("socket path has no parent")?;
    anybridge_core::storage::ensure_private_dir(dir)?;
    if path.exists() {
        // Refuse to steal the socket from a running daemon.
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("another anybridged is already running ({})", path.display());
        }
        std::fs::remove_file(path)?;
    }
    let l = UnixListener::bind(path)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

async fn serve_ipc(listener: UnixListener, daemon: Daemon, events: broadcast::Sender<serde_json::Value>) -> Result<()> {
    let my_uid = unsafe { libc::geteuid() };
    loop {
        let (stream, _) = listener.accept().await?;
        match stream.peer_cred() {
            Ok(c) if c.uid() == my_uid => {}
            Ok(c) => {
                tracing::warn!("rejecting IPC client with uid {}", c.uid());
                continue;
            }
            Err(e) => {
                tracing::warn!("cannot read IPC peer credentials: {e}");
                continue;
            }
        }
        let daemon = daemon.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, daemon, events).await {
                tracing::debug!("IPC client error: {e}");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, daemon: Daemon, events: broadcast::Sender<serde_json::Value>) -> Result<()> {
    let engine = &daemon.engine;
    let (r, mut w) = stream.into_split();
    let mut r = BufReader::new(r);
    let mut line = String::new();
    loop {
        line.clear();
        let n = (&mut r).take(MAX_LINE as u64 + 1).read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        if n > MAX_LINE {
            bail!("request too long");
        }
        let req: Request = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                write_json(&mut w, &Response::err(format!("bad request: {e}"))).await?;
                continue;
            }
        };
        // Hot path for real-time data: no response, errors are just dropped frames.
        if let Request::SendDatagram { peer, plugin, data } = &req {
            if let (Ok(id), Ok(bytes)) = (DeviceId::from_hex(peer), B64.decode(data)) {
                let _ = engine.send_datagram(&id, plugin, &bytes);
            }
            continue;
        }
        if let Request::Watch = req {
            let mut rx = events.subscribe();
            write_json(&mut w, &Response::ok(())).await?;
            loop {
                match rx.recv().await {
                    Ok(ev) => write_json(&mut w, &ev).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
        let resp = handle_request(&daemon, req).await;
        write_json(&mut w, &resp).await?;
    }
}

async fn write_json<W: AsyncWriteExt + Unpin>(w: &mut W, v: &impl serde::Serialize) -> Result<()> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    Ok(())
}

/// Accept, in order: an exact name, a unique name prefix ("pho" -> "Phone"), or a
/// unique device-id prefix (>= 4 hex chars). All case-insensitive.
fn resolve_peer(peers: &[PeerInfo], q: &str) -> Result<String> {
    let ql = q.trim().to_lowercase();
    if ql.is_empty() {
        bail!("empty device name");
    }
    let pick = |hits: Vec<&PeerInfo>| -> Option<Result<String>> {
        match hits.len() {
            0 => None,
            1 => Some(Ok(hits[0].peer_id.clone())),
            _ => Some(Err(anyhow::anyhow!(
                "{q:?} matches several devices ({}); be more specific",
                hits.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
            ))),
        }
    };
    let exact: Vec<_> = peers.iter().filter(|p| p.name.to_lowercase() == ql).collect();
    if let Some(r) = pick(exact) {
        return r;
    }
    let prefix: Vec<_> = peers.iter().filter(|p| p.name.to_lowercase().starts_with(&ql)).collect();
    if let Some(r) = pick(prefix) {
        return r;
    }
    if ql.len() >= 4 {
        let by_id: Vec<_> = peers.iter().filter(|p| p.peer_id.starts_with(&ql)).collect();
        if let Some(r) = pick(by_id) {
            return r;
        }
    }
    bail!("no paired device matches {q:?}")
}

async fn handle_request(daemon: &Daemon, req: Request) -> Response {
    let engine = &daemon.engine;
    let res: Result<serde_json::Value> = async {
        Ok(match req {
            Request::Status => {
                let peers = engine.peers();
                let mut m = HashMap::new();
                m.insert("local", serde_json::to_value(engine.local_info())?);
                m.insert("peers", serde_json::to_value(peers)?);
                serde_json::to_value(m)?
            }
            Request::Peers => serde_json::to_value(engine.peers())?,
            Request::PairStart => serde_json::to_value(engine.start_pairing()?)?,
            Request::PairCancel => {
                engine.cancel_pairing();
                serde_json::Value::Null
            }
            Request::PairJoin { uri } => serde_json::to_value(engine.join_pairing(&uri).await?)?,
            Request::Ping { peer, message } => {
                let id = resolve_peer(&engine.peers(), &peer)?;
                engine.send_ping(&id, message.as_deref()).await?;
                serde_json::Value::Null
            }
            Request::Unpair { peer } => {
                let id = resolve_peer(&engine.peers(), &peer)?;
                engine.unpair(&id).await?;
                serde_json::Value::Null
            }
            Request::NearbyStart => serde_json::json!({ "expires_in_secs": engine.start_nearby()? }),
            Request::NearbyStop => {
                engine.stop_nearby();
                serde_json::Value::Null
            }
            Request::NearbyList => serde_json::to_value(engine.nearby_devices())?,
            Request::PairNearby { device } => {
                let devs = engine.nearby_devices();
                let q = device.trim().to_lowercase();
                let hits: Vec<_> = devs.iter().filter(|d| d.id == q || d.name.to_lowercase() == q).collect();
                let id = match hits.as_slice() {
                    [one] => one.id.clone(),
                    [] => bail!("no nearby device matches {device:?}"),
                    _ => bail!("{device:?} is ambiguous"),
                };
                serde_json::to_value(engine.pair_nearby(&id).await?)?
            }
            Request::SasConfirm { request_id, accept } => {
                engine.confirm_sas(request_id, accept)?;
                serde_json::Value::Null
            }
            Request::Features { peer } => {
                let id = resolve_peer(&engine.peers(), &peer)?;
                serde_json::to_value(engine.plugin_settings(&id)?)?
            }
            Request::SetFeature { peer, feature, enabled } => {
                let id = resolve_peer(&engine.peers(), &peer)?;
                engine.set_plugin_enabled(&id, &feature, enabled)?;
                serde_json::Value::Null
            }
            Request::SendMessage { peer, plugin, msg_type, data } => {
                let id = DeviceId::from_hex(&peer)?;
                let bytes = B64.decode(&data).context("bad base64")?;
                engine.send_message(&id, &plugin, &msg_type, bytes).await?;
                serde_json::Value::Null
            }
            Request::SendFiles { peer, paths } => {
                let id = resolve_peer(&engine.peers(), &peer)?;
                let peer = DeviceId::from_hex(&id)?;
                // Open everything first so a bad path fails the request before anything is sent.
                let mut files = Vec::new();
                for p in &paths {
                    let path = Path::new(p);
                    if !path.is_absolute() {
                        bail!("{p}: path must be absolute");
                    }
                    let f = std::fs::File::open(path).with_context(|| format!("cannot open {p}"))?;
                    if f.metadata()?.is_dir() {
                        bail!("{p} is a folder; only files can be sent");
                    }
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
                    files.push((name, f));
                }
                let mut ids = Vec::new();
                for (name, f) in files {
                    ids.push(daemon.files.send_file(peer, &name, f)?);
                }
                serde_json::to_value(ids)?
            }
            Request::Transfers => serde_json::to_value(daemon.files.transfers())?,
            Request::CancelTransfer { id } => {
                if !daemon.files.cancel(id) {
                    bail!("no active transfer {id}");
                }
                serde_json::Value::Null
            }
            Request::ClearTransfers => {
                daemon.files.clear_finished();
                serde_json::Value::Null
            }
            Request::GetConfig => serde_json::json!({ "download_dir": daemon.store.dir() }),
            Request::SetDownloadDir { path } => {
                let dir = PathBuf::from(&path);
                if !dir.is_absolute() {
                    bail!("the download folder must be an absolute path");
                }
                std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {path}"))?;
                // Prove we can write there before switching.
                let probe = dir.join(format!(".anybridge-probe-{}", std::process::id()));
                std::fs::write(&probe, b"").with_context(|| format!("cannot write to {path}"))?;
                let _ = std::fs::remove_file(&probe);
                save_config_value(&daemon.config_path, "download_dir", toml::Value::String(path.clone()))?;
                daemon.store.set_dir(dir);
                tracing::info!("received files now go to {path}");
                serde_json::json!({ "download_dir": path })
            }
            Request::Radios => serde_json::to_value(*daemon.radios.lock().expect("radios lock"))?,
            Request::EnableRadio { radio } => {
                let radio = Radio::parse(&radio)?;
                radios::enable(radio).await?;
                if radio == Radio::Bluetooth {
                    daemon.bt_wake.notify_one();
                }
                tracing::info!("{radio:?} switched on at the user's request");
                serde_json::Value::Null
            }
            Request::Watch | Request::SendDatagram { .. } => unreachable!("handled by caller"),
        })
    }
    .await;
    match res {
        Ok(v) => Response { ok: true, data: v, error: None },
        Err(e) => Response::err(e),
    }
}

/// Set one key in config.toml, keeping everything else (including unknown keys) as is.
fn save_config_value(path: &Path, key: &str, value: toml::Value) -> Result<()> {
    let mut table: toml::Table = match std::fs::read_to_string(path) {
        Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).context(format!("reading {}", path.display())),
    };
    table.insert(key.to_string(), value);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, toml::to_string(&table)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ------------------------------------------------------------------ notifications

/// Notification bodies may be interpreted as markup by the notification server.
fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

struct Note {
    summary: String,
    body: String,
    urgency: u8,
    /// Received file: offer Open / Show in folder.
    file: Option<PathBuf>,
}

fn note_for(n: Notice) -> Option<Note> {
    let note = |summary: String, body: String, urgency: u8| Some(Note { summary, body, urgency, file: None });
    match n {
        Notice::Event(ev) => match ev {
            Event::PingReceived { name, message, .. } => note(name, message.unwrap_or_else(|| "Ping!".into()), 1),
            Event::PairingSucceeded { name, .. } => note("anybridge".into(), format!("Paired with {name}"), 1),
            Event::Unpaired { name, by_remote: true, .. } => note("anybridge".into(), format!("{name} unpaired this device"), 1),
            Event::PluginFaulted { plugin_id, reason } => note("anybridge".into(), format!("Plugin {plugin_id} disabled: {reason}"), 2),
            _ => None,
        },
        Notice::Transfer(t) => match (t.incoming, t.state) {
            (true, TransferState::Done) => Some(Note {
                summary: format!("Received from {}", t.peer_name),
                body: t.file_name.clone(),
                urgency: 1,
                file: t.location.map(PathBuf::from),
            }),
            (true, TransferState::Failed) => note(
                format!("Receiving from {} failed", t.peer_name),
                format!("{}: {}", t.file_name, t.error.unwrap_or_default()),
                1,
            ),
            (false, TransferState::Failed) => note(
                format!("Sending to {} failed", t.peer_name),
                format!("{}: {}", t.file_name, t.error.unwrap_or_default()),
                1,
            ),
            _ => None,
        },
    }
}

async fn notifier(mut rx: mpsc::UnboundedReceiver<Notice>) {
    let mut conn: Option<zbus::Connection> = None;
    // Notification id -> received file, for the action buttons.
    let files: Arc<std::sync::Mutex<HashMap<u32, PathBuf>>> = Arc::default();
    while let Some(n) = rx.recv().await {
        let Some(note) = note_for(n) else { continue };
        if conn.is_none() {
            match zbus::Connection::session().await {
                Ok(c) => {
                    tokio::spawn(watch_actions(c.clone(), files.clone()));
                    conn = Some(c);
                }
                Err(e) => {
                    tracing::warn!("cannot connect to the session bus for notifications: {e}");
                    continue;
                }
            }
        }
        let c = conn.as_ref().expect("connected");
        let mut hints: HashMap<&str, zbus::Variant> = HashMap::new();
        hints.insert("urgency", zbus::Variant::U8(note.urgency));
        hints.insert("desktop-entry", zbus::Variant::from("dev.anybridge.Anybridge"));
        let actions: Vec<&str> =
            if note.file.is_some() { vec!["default", "Open", "open", "Open", "folder", "Show in folder"] } else { Vec::new() };
        let body = (
            "anybridge",
            0u32,
            "phone",
            escape_markup(&note.summary),
            escape_markup(&note.body),
            actions,
            hints,
            -1i32,
        );
        match c
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &body,
            )
            .await
        {
            Ok(reply) => {
                if let (Some(f), Ok(id)) = (note.file, reply.body().deserialize::<u32>()) {
                    let mut m = files.lock().expect("files lock");
                    if m.len() > 64 {
                        m.clear();
                    }
                    m.insert(id, f);
                }
            }
            Err(e) => {
                tracing::warn!("notification failed: {e}");
                conn = None;
            }
        }
    }
}

/// Run notification buttons for received files.
async fn watch_actions(conn: zbus::Connection, files: Arc<std::sync::Mutex<HashMap<u32, PathBuf>>>) {
    use futures::StreamExt;
    let rule = match zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.Notifications")
        .member("ActionInvoked")
        .build()
    {
        Ok(r) => r,
        Err(e) => return tracing::warn!("notification actions unavailable: {e}"),
    };
    let mut stream = match zbus::MessageStream::for_match_rule(rule, &conn, None).await {
        Ok(s) => s,
        Err(e) => return tracing::warn!("notification actions unavailable: {e}"),
    };
    while let Some(Ok(msg)) = stream.next().await {
        let Ok((id, action)) = msg.body().deserialize::<(u32, String)>() else { continue };
        let Some(path) = files.lock().expect("files lock").get(&id).cloned() else { continue };
        match action.as_str() {
            "default" | "open" => spawn_detached("xdg-open", &[path.as_os_str()]),
            "folder" => show_in_folder(&conn, &path).await,
            _ => {}
        }
    }
}

fn spawn_detached(cmd: &str, args: &[&std::ffi::OsStr]) {
    if let Err(e) = std::process::Command::new(cmd).args(args).stdin(std::process::Stdio::null()).spawn() {
        tracing::warn!("cannot run {cmd}: {e}");
    }
}

/// Ask the file manager to highlight the file; fall back to opening its folder.
async fn show_in_folder(conn: &zbus::Connection, path: &Path) {
    let uri = file_uri(path);
    let ok = conn
        .call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![uri.as_str()], ""),
        )
        .await
        .is_ok();
    if !ok && let Some(dir) = path.parent() {
        spawn_detached("xdg-open", &[dir.as_os_str()]);
    }
}

fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.as_os_str().as_encoded_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
