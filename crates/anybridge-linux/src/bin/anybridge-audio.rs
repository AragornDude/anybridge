//! anybridge-audio: shows each paired device that can play audio (e.g. your phone) as a
//! PipeWire output, "anybridge: Pixel 8a". Whatever is played to it is Opus-encoded in
//! 10 ms frames and sent through anybridged as real-time datagrams.
//!
//! Runs as its own process so that PipeWire and the codec never share an address space with
//! the daemon that holds your keys. It talks to anybridged over the same 0600 Unix socket as
//! the CLI.
//!
//! Threads: PipeWire main loop (owns the sink streams; the realtime process callback only
//! copies samples), one encoder thread per sink, and a small tokio runtime for IPC.

use anybridge_audio::{self as audio, BITRATE_BLUETOOTH, BITRATE_WIFI, MSG_START, MSG_STOP, PLUGIN_ID, Start, Stop};
use anybridge_linux::ipc::{Request, Response};
use anybridge_linux::paths;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::Parser;
use pipewire as pw;
use pw::{properties::properties, spa};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// Stop streaming (letting the phone release its audio path) after this much silence.
const SILENCE_STOP: Duration = Duration::from_secs(3);
/// PipeWire stops calling us when nothing plays to the sink: stop promptly then, so the
/// phone doesn't sit on an empty buffer.
const NO_DATA_STOP: Duration = Duration::from_millis(500);
/// Re-check paired devices this often even without events.
const REFRESH: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(name = "anybridge-audio", version, about = "Expose paired devices as PipeWire audio outputs")]
struct Args {
    /// anybridged IPC socket (default: $XDG_RUNTIME_DIR/anybridge/anybridged.sock)
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Diagnostics: create an "anybridge: test" output that only encodes (sends nothing) and
    /// print packet statistics. Play something to it to check capture + encoding.
    #[arg(long)]
    test_sink: bool,
}

/// What the IPC side knows about a device, shared with its encoder thread.
#[derive(Default)]
struct PeerShared {
    connected: bool,
    transport: Option<String>,
    /// Bumped on every (re)connection so an ongoing stream re-announces itself.
    generation: u64,
}

enum Out {
    Datagram { peer: String, data: Vec<u8> },
    Message { peer: String, msg_type: &'static str, data: Vec<u8> },
}

enum PwCmd {
    Add { peer: String, description: String, frames: std_mpsc::SyncSender<Vec<f32>> },
    Remove { peer: String },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    let socket = match args.socket {
        Some(s) => s,
        None => paths::socket_path()?,
    };

    let (pw_tx, pw_rx) = pw::channel::channel::<PwCmd>();
    std::thread::Builder::new().name("pipewire".into()).spawn(move || {
        if let Err(e) = pipewire_thread(pw_rx) {
            tracing::error!("PipeWire thread failed: {e:#}");
            std::process::exit(1);
        }
    })?;

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    if args.test_sink {
        return rt.block_on(test_sink(pw_tx));
    }
    rt.block_on(async move {
        let mut backoff = Duration::from_secs(1);
        let mut state = Manager::new(pw_tx);
        loop {
            match run_ipc(&socket, &mut state).await {
                Ok(()) => {}
                Err(e) => tracing::warn!("lost anybridged ({e:#}); retrying in {}s", backoff.as_secs()),
            }
            state.mark_all_disconnected();
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(15));
        }
    })
}

async fn test_sink(pw_tx: pw::channel::Sender<PwCmd>) -> Result<()> {
    let (tx, rx) = std_mpsc::sync_channel::<Vec<f32>>(64);
    let _ = pw_tx.send(PwCmd::Add { peer: "test0000000000".into(), description: "test".into(), frames: tx });
    let shared = Arc::new(Mutex::new(PeerShared { connected: true, transport: Some("lan".into()), generation: 1 }));
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || encoder_thread("test0000000000".into(), rx, out_tx, shared));
    let (mut packets, mut bytes, mut t) = (0u64, 0u64, Instant::now());
    while let Some(o) = out_rx.recv().await {
        match o {
            Out::Datagram { data, .. } => {
                packets += 1;
                bytes += data.len() as u64;
            }
            Out::Message { msg_type, .. } => println!("control: {msg_type}"),
        }
        if t.elapsed() >= Duration::from_secs(1) {
            println!("{packets} packets/s, {:.0} kbps", bytes as f64 * 8.0 / 1000.0 / t.elapsed().as_secs_f64());
            (packets, bytes, t) = (0, 0, Instant::now());
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------- PipeWire side

fn pipewire_thread(rx: pw::channel::Receiver<PwCmd>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    type Entry = (pw::stream::StreamRc, pw::stream::StreamListener<std_mpsc::SyncSender<Vec<f32>>>);
    let sinks: Rc<RefCell<HashMap<String, Entry>>> = Rc::new(RefCell::new(HashMap::new()));

    let _attached = rx.attach(mainloop.loop_(), {
        let sinks = sinks.clone();
        let core = core.clone();
        move |cmd| match cmd {
            PwCmd::Add { peer, description, frames } => match create_sink(&core, &peer, &description, frames) {
                Ok(entry) => {
                    tracing::info!("audio output \"anybridge: {description}\" ready");
                    sinks.borrow_mut().insert(peer, entry);
                }
                Err(e) => tracing::error!("cannot create audio output for {description}: {e:#}"),
            },
            PwCmd::Remove { peer } => {
                if let Some((stream, _l)) = sinks.borrow_mut().remove(&peer) {
                    let _ = stream.disconnect();
                }
            }
        }
    });
    mainloop.run();
    Ok(())
}

fn create_sink(
    core: &pw::core::CoreRc,
    peer: &str,
    description: &str,
    frames: std_mpsc::SyncSender<Vec<f32>>,
) -> Result<(pw::stream::StreamRc, pw::stream::StreamListener<std_mpsc::SyncSender<Vec<f32>>>)> {
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::NODE_NAME => format!("anybridge.{}", &peer[..12.min(peer.len())]),
        *pw::keys::NODE_DESCRIPTION => format!("anybridge: {description}"),
        // Small graph quantum (~5 ms) when we drive it; part of the 150 ms budget.
        *pw::keys::NODE_LATENCY => "256/48000",
        "device.icon-name" => "phone",
    };
    let stream = pw::stream::StreamRc::new(core.clone(), "anybridge-audio", props)?;
    let listener = stream
        .add_local_listener_with_user_data(frames)
        .process(|stream, tx| {
            // Realtime thread: copy out and hand off, never block.
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let size = d.chunk().size() as usize;
            if let Some(bytes) = d.data() {
                let n = size.min(bytes.len()) / 4;
                let samples: Vec<f32> =
                    bytes[..n * 4].as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
                let _ = tx.try_send(samples);
            }
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(audio::SAMPLE_RATE);
    info.set_channels(audio::CHANNELS as u32);
    let mut position = [0u32; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow::anyhow!("format pod: {e:?}"))?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).context("format pod")?];
    // No AUTOCONNECT: with media.class Audio/Sink this stream *is* an output device that
    // applications (and the session manager) connect to.
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    Ok((stream, listener))
}

// ----------------------------------------------------------------------------- encoder threads

fn encoder_thread(peer: String, frames: std_mpsc::Receiver<Vec<f32>>, out: mpsc::UnboundedSender<Out>, shared: Arc<Mutex<PeerShared>>) {
    let mut sender: Option<(audio::Sender, u64, i32)> = None; // (encoder, generation, bitrate)
    let mut last_sound = Instant::now() - SILENCE_STOP;
    let mut last_data = Instant::now() - NO_DATA_STOP;
    let mut next_stream: u16 = rand_u16();
    loop {
        let chunk = match frames.recv_timeout(Duration::from_millis(100)) {
            Ok(c) => Some(c),
            Err(std_mpsc::RecvTimeoutError::Timeout) => None,
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let (connected, generation, bitrate) = {
            let s = shared.lock().expect("peer lock");
            let bitrate = if s.transport.as_deref() == Some("bluetooth") { BITRATE_BLUETOOTH } else { BITRATE_WIFI };
            (s.connected, s.generation, bitrate)
        };
        if chunk.is_some() {
            last_data = Instant::now();
        }
        if chunk.as_ref().is_some_and(|c| !audio::is_silent(c)) {
            last_sound = Instant::now();
        }
        let sounding = last_sound.elapsed() < SILENCE_STOP && last_data.elapsed() < NO_DATA_STOP;

        // Stop when silent for a while or the device went away.
        if sender.is_some() && (!sounding || !connected) {
            let (s, _, _) = sender.take().expect("checked");
            if connected {
                let _ = out.send(Out::Message { peer: peer.clone(), msg_type: MSG_STOP, data: audio::encode_msg(&Stop { stream: s.stream() }) });
            }
            tracing::info!("stream to {} stopped", &peer[..8]);
        }
        let Some(chunk) = chunk else { continue };
        if !sounding || !connected {
            continue;
        }
        // (Re)start: new sound, or the device reconnected mid-stream.
        if sender.as_ref().is_none_or(|(_, g, _)| *g != generation) {
            match audio::Sender::new(next_stream, bitrate) {
                Ok(s) => {
                    let _ = out.send(Out::Message { peer: peer.clone(), msg_type: MSG_START, data: audio::encode_msg(&Start::new(next_stream)) });
                    tracing::info!("stream {next_stream} to {} started at {} kbps", &peer[..8], bitrate / 1000);
                    sender = Some((s, generation, bitrate));
                    next_stream = next_stream.wrapping_add(1);
                }
                Err(e) => {
                    tracing::error!("opus encoder: {e}");
                    continue;
                }
            }
        }
        let (s, _, current_rate) = sender.as_mut().expect("just set");
        if *current_rate != bitrate && s.set_bitrate(bitrate).is_ok() {
            tracing::info!("bitrate to {} now {} kbps", &peer[..8], bitrate / 1000);
            *current_rate = bitrate;
        }
        match s.push(&chunk) {
            Ok(packets) => {
                for p in packets {
                    let _ = out.send(Out::Datagram { peer: peer.clone(), data: p.encode() });
                }
            }
            Err(e) => tracing::warn!("encode failed: {e}"),
        }
    }
}

fn rand_u16() -> u16 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (t.subsec_nanos() ^ std::process::id()) as u16
}

// ----------------------------------------------------------------------------- IPC side

struct Manager {
    pw: pw::channel::Sender<PwCmd>,
    peers: HashMap<String, Arc<Mutex<PeerShared>>>,
    out_tx: mpsc::UnboundedSender<Out>,
    out_rx: Option<mpsc::UnboundedReceiver<Out>>,
}

impl Manager {
    fn new(pw: pw::channel::Sender<PwCmd>) -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        Manager { pw, peers: HashMap::new(), out_tx, out_rx: Some(out_rx) }
    }

    fn mark_all_disconnected(&mut self) {
        for s in self.peers.values() {
            s.lock().expect("peer lock").connected = false;
        }
    }

    /// Make the set of sinks match the paired devices that support audio.
    fn sync(&mut self, peers: &[serde_json::Value]) {
        let mut wanted = HashMap::new();
        for p in peers {
            let has_audio = p["features"].as_array().is_some_and(|f| f.iter().any(|x| x.as_str() == Some(PLUGIN_ID)));
            if let (Some(id), Some(name), true) = (p["peer_id"].as_str(), p["name"].as_str(), has_audio) {
                wanted.insert(id.to_string(), (name.to_string(), p));
            }
        }
        self.peers.retain(|id, _| {
            let keep = wanted.contains_key(id);
            if !keep {
                let _ = self.pw.send(PwCmd::Remove { peer: id.clone() });
            }
            keep
        });
        for (id, (name, p)) in wanted {
            let shared = self.peers.entry(id.clone()).or_insert_with(|| {
                let shared = Arc::new(Mutex::new(PeerShared::default()));
                let (tx, rx) = std_mpsc::sync_channel::<Vec<f32>>(64);
                let _ = self.pw.send(PwCmd::Add { peer: id.clone(), description: name.clone(), frames: tx });
                let (peer, out, sh) = (id.clone(), self.out_tx.clone(), shared.clone());
                std::thread::Builder::new()
                    .name("anybridge-encode".into())
                    .spawn(move || encoder_thread(peer, rx, out, sh))
                    .expect("spawn encoder");
                shared
            });
            let mut s = shared.lock().expect("peer lock");
            let connected = p["connected"].as_bool().unwrap_or(false);
            let transport = p["transport"].as_str().map(str::to_string);
            if connected && (!s.connected || s.transport != transport) {
                s.generation += 1;
            }
            s.connected = connected;
            s.transport = transport;
        }
    }
}

struct Conn {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    w: tokio::net::unix::OwnedWriteHalf,
}

impl Conn {
    async fn open(path: &PathBuf) -> Result<Self> {
        let s = UnixStream::connect(path).await.with_context(|| format!("connecting to {}", path.display()))?;
        let (r, w) = s.into_split();
        Ok(Conn { lines: BufReader::new(r).lines(), w })
    }
    async fn send(&mut self, req: &Request) -> Result<()> {
        let mut s = serde_json::to_string(req)?;
        s.push('\n');
        self.w.write_all(s.as_bytes()).await?;
        Ok(())
    }
    async fn call(&mut self, req: &Request) -> Result<serde_json::Value> {
        self.send(req).await?;
        let line = self.lines.next_line().await?.context("daemon closed the connection")?;
        let resp: Response = serde_json::from_str(&line)?;
        if !resp.ok {
            bail!(resp.error.unwrap_or_default());
        }
        Ok(resp.data)
    }
}

async fn run_ipc(socket: &PathBuf, m: &mut Manager) -> Result<()> {
    let mut ctl = Conn::open(socket).await?;
    let mut data = Conn::open(socket).await?;
    let mut watch = Conn::open(socket).await?;
    watch.call(&Request::Watch).await?;
    tracing::info!("connected to anybridged");
    let mut out_rx = m.out_rx.take().expect("receiver available");
    let res: Result<()> = async {
        let mut tick = tokio::time::interval(REFRESH);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let peers = ctl.call(&Request::Peers).await?;
                    m.sync(peers.as_array().map(Vec::as_slice).unwrap_or(&[]));
                }
                ev = watch.lines.next_line() => {
                    let Some(ev) = ev? else { bail!("daemon closed the event stream") };
                    if ev.contains("peer_") || ev.contains("pairing_succeeded") || ev.contains("unpaired") {
                        let peers = ctl.call(&Request::Peers).await?;
                        m.sync(peers.as_array().map(Vec::as_slice).unwrap_or(&[]));
                    }
                }
                o = out_rx.recv() => match o {
                    Some(Out::Datagram { peer, data: d }) => {
                        data.send(&Request::SendDatagram { peer, plugin: PLUGIN_ID.into(), data: B64.encode(d) }).await?;
                    }
                    Some(Out::Message { peer, msg_type, data: d }) => {
                        let req = Request::SendMessage { peer, plugin: PLUGIN_ID.into(), msg_type: msg_type.into(), data: B64.encode(d) };
                        if let Err(e) = ctl.call(&req).await {
                            tracing::debug!("{msg_type} not delivered: {e:#}");
                        }
                    }
                    None => bail!("encoders gone"),
                }
            }
        }
    }
    .await;
    m.out_rx = Some(out_rx);
    res
}
