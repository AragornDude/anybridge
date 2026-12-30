//! anybridge: command-line client for anybridged.

use anybridge_linux::ipc::{Request, Response};
use anybridge_linux::paths;
use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

#[derive(Parser)]
#[command(name = "anybridge", version, about = "Control the anybridge daemon")]
struct Cli {
    /// IPC socket path (default: $XDG_RUNTIME_DIR/anybridge/anybridged.sock)
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    /// Print raw JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show this device and paired devices
    Status,
    /// Pair a new device. Default: show a QR code to scan (most secure).
    /// With --nearby: find devices on this network and compare a 6-digit code instead.
    Pair {
        /// Print only the link, no QR code
        #[arg(long)]
        no_qr: bool,
        /// Pair with a nearby device by comparing codes (both devices must be in pairing mode)
        #[arg(long, conflicts_with = "no_qr")]
        nearby: bool,
    },
    /// Pair using a link shown by another device
    Join { uri: String },
    /// Send a ping (shows a notification on the other device)
    Ping {
        /// Device name or id prefix
        device: String,
        /// Optional message
        message: Vec<String>,
    },
    /// Forget a paired device (also tells it to forget us)
    Unpair { device: String },
    /// Show or change per-device features, e.g. `anybridge feature phone audio off`
    Feature {
        device: String,
        /// audio | ping | files (or a full id like core.audio)
        feature: Option<String>,
        /// on | off
        state: Option<String>,
    },
    /// Send files to a device, e.g. `anybridge send phone photo.jpg notes.pdf`
    Send {
        device: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Queue the files and return immediately instead of showing progress
        #[arg(long)]
        background: bool,
    },
    /// List active and recent file transfers
    Transfers {
        /// Forget finished transfers
        #[arg(long)]
        clear: bool,
    },
    /// Cancel a file transfer (id from `anybridge transfers`)
    Cancel { id: u64 },
    /// Show or change settings, e.g. `anybridge config download-dir ~/Phone`
    Config {
        /// download-dir
        key: Option<String>,
        value: Option<PathBuf>,
    },
    /// Switch Wi-Fi or Bluetooth on (anybridge never switches radios off)
    Enable {
        /// wifi | bluetooth
        radio: String,
    },
    /// Stream daemon events
    Watch,
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell)
    #[command(hide = true)]
    Completions { shell: clap_complete::Shell },
}

struct Conn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Conn {
    async fn open(path: &PathBuf) -> Result<Self> {
        let s = UnixStream::connect(path)
            .await
            .with_context(|| format!("cannot reach anybridged at {} (is it running?)", path.display()))?;
        let (r, w) = s.into_split();
        Ok(Conn { lines: BufReader::new(r).lines(), w })
    }

    async fn call(&mut self, req: &Request) -> Result<serde_json::Value> {
        let mut s = serde_json::to_string(req)?;
        s.push('\n');
        self.w.write_all(s.as_bytes()).await?;
        let line = self.lines.next_line().await?.context("daemon closed the connection")?;
        let resp: Response = serde_json::from_str(&line)?;
        if !resp.ok {
            let err = resp.error.unwrap_or_else(|| "unknown error".into());
            if err.contains("unknown variant") {
                bail!(
                    "the running anybridged is older than this anybridge command (it doesn't know this request).\n\
                     Restart it to use the new version: systemctl --user restart anybridged anybridge-audio"
                );
            }
            bail!(err);
        }
        Ok(resp.data)
    }

    async fn next_event(&mut self) -> Result<Option<serde_json::Value>> {
        Ok(match self.lines.next_line().await? {
            Some(l) => Some(serde_json::from_str(&l)?),
            None => None,
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let code = match run().await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    };
    // Exit explicitly: never wait on the runtime to wind down (e.g. a blocked stdin read).
    std::process::exit(code);
}

/// Read stdin lines on a plain thread. tokio's stdin cannot be cancelled, which kept the
/// process alive after pairing finished or Ctrl-C was pressed.
fn stdin_lines() -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        loop {
            line.clear();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

fn print_peers(peers: &serde_json::Value) {
    let Some(arr) = peers.as_array() else { return };
    if arr.is_empty() {
        println!("  (no paired devices — run `anybridge pair`)");
    }
    for p in arr {
        let id = p["peer_id"].as_str().unwrap_or("");
        let state = if p["connected"].as_bool().unwrap_or(false) {
            format!("connected via {} ({})", p["transport"].as_str().unwrap_or("?"), p["address"].as_str().unwrap_or("?"))
        } else {
            "offline".into()
        };
        println!("  {:<24} {}  {}", p["name"].as_str().unwrap_or("?"), &id[..id.len().min(12)], state);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Completions { shell } = cli.cmd {
        clap_complete::generate(shell, &mut Cli::command(), "anybridge", &mut std::io::stdout());
        return Ok(());
    }
    let socket = match cli.socket.clone() {
        Some(s) => s,
        None => paths::socket_path()?,
    };
    let mut c = Conn::open(&socket).await?;
    match cli.cmd {
        Cmd::Status => {
            let v = c.call(&Request::Status).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let l = &v["local"];
            println!("This device: {}", l["name"].as_str().unwrap_or("?"));
            println!("  id   {}", l["device_id"].as_str().unwrap_or("?"));
            println!("  port {}", l["listen_port"]);
            // Older daemons don't know this request; just leave the line out.
            if let Ok(r) = c.call(&Request::Radios).await {
                let show = |s: &serde_json::Value| match s.as_str() {
                    Some("on") => "on",
                    Some("off") => "OFF (anybridge enable …)",
                    Some("blocked") => "OFF (hardware switch)",
                    _ => "not present",
                };
                println!("  Wi-Fi {}, Bluetooth {}", show(&r["wifi"]), show(&r["bluetooth"]));
            }
            println!("Paired devices:");
            print_peers(&v["peers"]);
        }
        Cmd::Enable { radio } => {
            c.call(&Request::EnableRadio { radio: radio.clone() }).await?;
            println!("{radio} is on.");
        }
        Cmd::Pair { nearby: true, .. } => pair_nearby(&socket, c).await?,
        Cmd::Pair { no_qr, nearby: false } => {
            // Subscribe first so the result cannot be missed.
            let mut watch = Conn::open(&socket).await?;
            watch.call(&Request::Watch).await?;
            let offer = c.call(&Request::PairStart).await?;
            let uri = offer["uri"].as_str().context("daemon returned no uri")?.to_string();
            if !no_qr {
                qr2term::print_qr(&uri).context("rendering QR code")?;
            }
            println!("\nScan this with the anybridge app, or run on another computer:\n  anybridge join '{uri}'\n");
            println!("Waiting up to {}s for the other device…", offer["expires_in_secs"]);
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        let _ = c.call(&Request::PairCancel).await;
                        bail!("pairing cancelled");
                    }
                    ev = watch.next_event() => {
                        let Some(ev) = ev? else { bail!("daemon went away") };
                        match ev["event"].as_str() {
                            Some("pairing_succeeded") => {
                                println!("Paired with {}.", ev["name"].as_str().unwrap_or("?"));
                                return Ok(());
                            }
                            Some("pairing_failed") => eprintln!("A pairing attempt failed: {}", ev["reason"].as_str().unwrap_or("?")),
                            Some("pairing_expired") => bail!("pairing window expired"),
                            _ => {}
                        }
                    }
                }
            }
        }
        Cmd::Join { uri } => {
            let v = c.call(&Request::PairJoin { uri }).await?;
            println!("Paired with {}.", v["name"].as_str().unwrap_or("?"));
        }
        Cmd::Ping { device, message } => {
            let message = if message.is_empty() { None } else { Some(message.join(" ")) };
            c.call(&Request::Ping { peer: device, message }).await?;
            println!("Ping sent.");
        }
        Cmd::Unpair { device } => {
            c.call(&Request::Unpair { peer: device }).await?;
            println!("Unpaired.");
        }
        Cmd::Feature { device, feature, state } => match (feature, state) {
            (None, _) => {
                let v = c.call(&Request::Features { peer: device }).await?;
                for f in v.as_array().into_iter().flatten() {
                    let id = f["id"].as_str().unwrap_or("?");
                    let on = f["enabled"].as_bool().unwrap_or(false);
                    println!("  {:<8} {}", feature_short(id), if on { "on" } else { "off" });
                }
            }
            (Some(_), None) => bail!("say `on` or `off`"),
            (Some(feature), Some(state)) => {
                let enabled = match state.as_str() {
                    "on" | "enable" | "true" => true,
                    "off" | "disable" | "false" => false,
                    other => bail!("expected on/off, got {other:?}"),
                };
                let feature = feature_id(&feature);
                c.call(&Request::SetFeature { peer: device, feature: feature.clone(), enabled }).await?;
                println!("{} {}.", feature_short(&feature), if enabled { "enabled" } else { "disabled" });
            }
        },
        Cmd::Send { device, files, background } => send_files(&socket, c, device, files, background).await?,
        Cmd::Transfers { clear } => {
            if clear {
                c.call(&Request::ClearTransfers).await?;
            }
            let v = c.call(&Request::Transfers).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v)?);
                return Ok(());
            }
            let list = v.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No transfers.");
            }
            for t in &list {
                println!("{}", transfer_line(t));
            }
        }
        Cmd::Cancel { id } => {
            c.call(&Request::CancelTransfer { id }).await?;
            println!("Cancelled.");
        }
        Cmd::Config { key, value } => match (key.as_deref(), value) {
            (None, _) => {
                let v = c.call(&Request::GetConfig).await?;
                println!("download-dir  {}", v["download_dir"].as_str().unwrap_or("?"));
            }
            (Some("download-dir"), None) => {
                let v = c.call(&Request::GetConfig).await?;
                println!("{}", v["download_dir"].as_str().unwrap_or("?"));
            }
            (Some("download-dir"), Some(dir)) => {
                let dir = std::path::absolute(&dir).context("invalid path")?;
                let v = c.call(&Request::SetDownloadDir { path: dir.to_string_lossy().into_owned() }).await?;
                println!("Received files will be saved to {}", v["download_dir"].as_str().unwrap_or("?"));
            }
            (Some(k), _) => bail!("unknown setting {k:?} (known: download-dir)"),
        },
        Cmd::Completions { .. } => unreachable!("handled before connecting"),
        Cmd::Watch => {
            c.call(&Request::Watch).await?;
            while let Some(ev) = c.next_event().await? {
                println!("{ev}");
            }
        }
    }
    Ok(())
}

fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn transfer_line(t: &serde_json::Value) -> String {
    let size = t["size"].as_u64().unwrap_or(0);
    let done = t["transferred"].as_u64().unwrap_or(0);
    let pct = (done * 100).checked_div(size).unwrap_or(100);
    let dir = if t["incoming"].as_bool() == Some(true) { "from" } else { "to" };
    let state = t["state"].as_str().unwrap_or("?");
    let detail = match state {
        "active" => {
            let rate = t["bytes_per_sec"].as_u64().unwrap_or(0);
            format!("{pct:>3}%  {} / {}  {}/s", human(done), human(size), human(rate))
        }
        "done" => match t["location"].as_str() {
            Some(l) => format!("done  {} → {l}", human(size)),
            None => format!("done  {}", human(size)),
        },
        "failed" | "cancelled" => format!("{state}: {}", t["error"].as_str().unwrap_or("")),
        "waiting" => format!("{pct:>3}%  waiting for the device to reconnect"),
        other => other.to_string(),
    };
    format!(
        "  [{}] {} {} {}  {}",
        t["id"],
        t["file_name"].as_str().unwrap_or("?"),
        dir,
        t["peer_name"].as_str().unwrap_or("?"),
        detail
    )
}

/// Queue files and follow their progress until all are finished.
async fn send_files(socket: &PathBuf, mut c: Conn, device: String, files: Vec<PathBuf>, background: bool) -> Result<()> {
    let mut paths = Vec::new();
    for f in &files {
        let p = std::path::absolute(f).with_context(|| format!("invalid path {}", f.display()))?;
        if p.is_dir() {
            bail!("{} is a folder; only files can be sent", f.display());
        }
        paths.push(p.to_string_lossy().into_owned());
    }
    let mut watch = Conn::open(socket).await?;
    watch.call(&Request::Watch).await?;
    let ids: Vec<u64> = serde_json::from_value(c.call(&Request::SendFiles { peer: device, paths }).await?)?;
    if background {
        println!("Queued {} file(s). Follow with `anybridge transfers`.", ids.len());
        return Ok(());
    }
    let mut open: std::collections::HashSet<u64> = ids.iter().copied().collect();
    let mut failed = 0;
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let mut last_line = String::new();
    while !open.is_empty() {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if tty { println!(); }
                println!("Stopped watching; the transfer continues in the background (cancel with `anybridge cancel <id>`).");
                return Ok(());
            }
            ev = watch.next_event() => {
                let Some(ev) = ev? else { bail!("daemon went away") };
                if ev["event"].as_str() != Some("transfer") {
                    continue;
                }
                let t = &ev["transfer"];
                let Some(id) = t["id"].as_u64() else { continue };
                if !open.contains(&id) {
                    continue;
                }
                let line = transfer_line(t);
                let finished = matches!(t["state"].as_str(), Some("done" | "failed" | "cancelled"));
                if tty && !finished {
                    use std::io::Write;
                    print!("\r\x1b[2K{line}");
                    let _ = std::io::stdout().flush();
                } else if finished || line != last_line {
                    if tty { print!("\r\x1b[2K"); }
                    println!("{line}");
                }
                last_line = line;
                if finished {
                    open.remove(&id);
                    if t["state"].as_str() != Some("done") {
                        failed += 1;
                    }
                }
            }
        }
    }
    if failed > 0 {
        bail!("{failed} file(s) were not sent");
    }
    Ok(())
}

fn feature_id(name: &str) -> String {
    if name.contains('.') { name.to_string() } else { format!("core.{name}") }
}

fn feature_short(id: &str) -> &str {
    id.strip_prefix("core.").unwrap_or(id)
}

/// Interactive nearby pairing: list devices, pick one by number, compare codes.
async fn pair_nearby(socket: &PathBuf, mut c: Conn) -> Result<()> {
    let mut watch = Conn::open(socket).await?;
    watch.call(&Request::Watch).await?;
    let v = c.call(&Request::NearbyStart).await?;
    println!("This device is discoverable for {}s. Open \"Pair nearby\" on the other device.", v["expires_in_secs"]);
    println!("Type a number to pair with a device listed below. Ctrl-C to cancel.\n");
    let mut stdin = stdin_lines();
    let mut stdin_open = true;
    let mut devices: Vec<serde_json::Value> = Vec::new();
    let mut pending: Option<u64> = None;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = c.call(&Request::NearbyStop).await;
                bail!("pairing cancelled");
            }
            ev = watch.next_event() => {
                let Some(ev) = ev? else { bail!("daemon went away") };
                match ev["event"].as_str() {
                    Some("nearby_changed") => {
                        let list = c.call(&Request::NearbyList).await?;
                        devices = list.as_array().cloned().unwrap_or_default();
                        if pending.is_none() {
                            if devices.is_empty() {
                                println!("  (no devices in pairing mode yet)");
                            } else {
                                println!("Nearby devices:");
                                for (i, d) in devices.iter().enumerate() {
                                    println!("  [{}] {}  ({})", i + 1, d["name"].as_str().unwrap_or("?"), d["address"].as_str().unwrap_or("?"));
                                }
                            }
                        }
                    }
                    Some("sas_confirm_request") => {
                        pending = ev["request_id"].as_u64();
                        println!("\nPairing with {}", ev["name"].as_str().unwrap_or("?"));
                        println!("\n      Code:  {}\n", ev["code"].as_str().unwrap_or("?"));
                        println!("Check the other device shows exactly the same code.");
                        print!("Do the codes match? [y/N] ");
                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                    }
                    Some("sas_dismissed") => {
                        if pending == ev["request_id"].as_u64() {
                            pending = None;
                        }
                    }
                    Some("pairing_succeeded") => {
                        println!("\nPaired with {}.", ev["name"].as_str().unwrap_or("?"));
                        return Ok(());
                    }
                    Some("pairing_failed") => {
                        pending = None;
                        eprintln!("\nPairing failed: {}", ev["reason"].as_str().unwrap_or("?"));
                    }
                    Some("nearby_ended") => bail!("pairing window closed"),
                    _ => {}
                }
            }
            line = stdin.recv(), if stdin_open => {
                let Some(line) = line else {
                    // stdin closed (e.g. piped input ended): keep handling events.
                    stdin_open = false;
                    continue;
                };
                let line = line.trim().to_lowercase();
                if let Some(id) = pending.take() {
                    let accept = line == "y" || line == "yes";
                    if let Err(e) = c.call(&Request::SasConfirm { request_id: id, accept }).await {
                        eprintln!("{e}");
                    }
                    println!("{}", if accept { "Waiting for the other device…" } else { "Rejected." });
                    continue;
                }
                let Some(d) = line.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| devices.get(i)) else {
                    if !line.is_empty() { eprintln!("Type the number of a device from the list."); }
                    continue;
                };
                let id = d["id"].as_str().unwrap_or_default().to_string();
                println!("Connecting to {}…", d["name"].as_str().unwrap_or("?"));
                let socket = socket.clone();
                tokio::spawn(async move {
                    let res = async {
                        let mut pc = Conn::open(&socket).await?;
                        pc.call(&Request::PairNearby { device: id }).await
                    }.await;
                    if let Err(e) = res {
                        eprintln!("\nPairing failed: {e:#}");
                    }
                });
            }
        }
    }
}
