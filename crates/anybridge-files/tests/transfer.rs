//! End-to-end: two real engines paired over loopback, transferring through the full stack
//! (TCP, Noise, session stream channel, flow control, disk).

use anybridge_core::{DeviceId, Engine, EngineConfig, Event, EventSink, FileSecretStore, LocalAddr};
use anybridge_files::dirstore::DirStore;
use anybridge_files::{FilesPlugin, TransferInfo, TransferObserver, TransferState};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

struct Events(mpsc::UnboundedSender<Event>);
impl EventSink for Events {
    fn on_event(&self, e: Event) {
        let _ = self.0.send(e);
    }
}

struct Obs(mpsc::UnboundedSender<TransferInfo>);
impl TransferObserver for Obs {
    fn on_transfer(&self, t: &TransferInfo) {
        let _ = self.0.send(t.clone());
    }
}

struct Node {
    engine: Engine,
    files: FilesPlugin,
    events: mpsc::UnboundedReceiver<Event>,
    transfers: mpsc::UnboundedReceiver<TransferInfo>,
    inbox: PathBuf,
}

async fn node(root: &Path, name: &str) -> Node {
    let (etx, events) = mpsc::unbounded_channel();
    let (ttx, transfers) = mpsc::unbounded_channel();
    let inbox = root.join(name).join("inbox");
    let files = FilesPlugin::new(Arc::new(DirStore::new(&inbox)), Arc::new(Obs(ttx)));
    let mut cfg = EngineConfig::new(root.join(name).join("data"), name);
    cfg.listen_port = 0;
    cfg.lan_beacon = false;
    cfg.beacon_port = 20000 + (rand::random::<u16>() % 40000);
    cfg.advertise_loopback = true;
    let secrets = Arc::new(FileSecretStore::new(root.join(name).join("secrets")).unwrap());
    let engine = Engine::with_plugins(cfg, secrets, Arc::new(Events(etx)), vec![Arc::new(files.clone())]).unwrap();
    engine.set_local_addrs(loopback());
    engine.start().await.unwrap();
    Node { engine, files, events, transfers, inbox }
}

fn loopback() -> Vec<LocalAddr> {
    vec![LocalAddr { ip: "127.0.0.1".parse().unwrap(), prefix: 8 }]
}

async fn wait_event(rx: &mut mpsc::UnboundedReceiver<Event>, f: impl Fn(&Event) -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let e = rx.recv().await.expect("events");
            if f(&e) {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for event");
}

async fn wait_transfer(rx: &mut mpsc::UnboundedReceiver<TransferInfo>, secs: u64, f: impl Fn(&TransferInfo) -> bool) -> TransferInfo {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            let t = rx.recv().await.expect("transfers");
            if f(&t) {
                return t;
            }
        }
    })
    .await
    .expect("timed out waiting for transfer")
}

async fn paired_pair(root: &Path) -> (Node, Node) {
    let mut a = node(root, "alice").await;
    let mut b = node(root, "bob").await;
    let offer = a.engine.start_pairing().unwrap();
    b.engine.join_pairing(&offer.uri).await.unwrap();
    wait_event(&mut a.events, |e| matches!(e, Event::PeerConnected { .. })).await;
    wait_event(&mut b.events, |e| matches!(e, Event::PeerConnected { .. })).await;
    (a, b)
}

fn id_of(e: &Engine) -> DeviceId {
    e.device_id()
}

fn random_file(dir: &Path, name: &str, size: usize) -> (PathBuf, Vec<u8>) {
    std::fs::create_dir_all(dir).unwrap();
    let mut data = vec![0u8; size];
    let mut x: u64 = rand::random();
    for chunk in data.chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let b = x.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    let p = dir.join(name);
    std::fs::File::create(&p).unwrap().write_all(&data).unwrap();
    (p, data)
}

fn part_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|r| r.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".part")).collect())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_file_arrives_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, mut b) = paired_pair(tmp.path()).await;
    let (src, data) = random_file(&tmp.path().join("src"), "big.bin", 64 << 20);
    let started = std::time::Instant::now();
    let mut a = a;
    a.files.send_file(id_of(&b.engine), "big.bin", std::fs::File::open(&src).unwrap()).unwrap();
    let done = wait_transfer(&mut b.transfers, 60, |t| t.incoming && t.state.is_finished()).await;
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    let secs = started.elapsed().as_secs_f64();
    eprintln!("64 MiB in {secs:.2}s = {:.0} MB/s", (64 << 20) as f64 / secs / 1e6);
    let got = std::fs::read(done.location.as_ref().unwrap()).unwrap();
    assert!(got == data, "content differs");
    assert_eq!(Path::new(done.location.as_ref().unwrap()), b.inbox.join("big.bin"));
    let sent = wait_transfer(&mut a.transfers, 10, |t| !t.incoming && t.state.is_finished()).await;
    assert_eq!(sent.state, TransferState::Done);
    assert!(part_files(&b.inbox).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfer_resumes_after_connection_loss() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, mut b) = paired_pair(tmp.path()).await;
    let (src, data) = random_file(&tmp.path().join("src"), "resume.bin", 192 << 20);
    a.files.send_file(id_of(&b.engine), "resume.bin", std::fs::File::open(&src).unwrap()).unwrap();
    let before = wait_transfer(&mut b.transfers, 60, |t| t.incoming && t.transferred >= 32 << 20).await;

    // Pull the network out from under both sides (closes every TCP session on 127.0.0.1).
    a.engine.set_local_addrs(Vec::new());
    b.engine.set_local_addrs(Vec::new());
    wait_event(&mut b.events, |e| matches!(e, Event::PeerDisconnected { .. })).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    a.engine.set_local_addrs(loopback());
    b.engine.set_local_addrs(loopback());
    a.engine.network_changed();

    // Progress must never go backwards (it resumed rather than restarting).
    let mut last = before.transferred;
    let done = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let t = b.transfers.recv().await.unwrap();
            if !t.incoming {
                continue;
            }
            assert!(t.transferred >= last, "progress went backwards: {} < {last}", t.transferred);
            last = t.transferred;
            if t.state.is_finished() {
                return t;
            }
        }
    })
    .await
    .expect("transfer did not finish");
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    let got = std::fs::read(done.location.unwrap()).unwrap();
    assert!(got == data, "content differs after resume");
    assert!(part_files(&b.inbox).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_cleans_up_both_sides() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut a, mut b) = paired_pair(tmp.path()).await;
    let (src, _) = random_file(&tmp.path().join("src"), "cancel.bin", 256 << 20);
    let h = a.files.send_file(id_of(&b.engine), "cancel.bin", std::fs::File::open(&src).unwrap()).unwrap();
    wait_transfer(&mut b.transfers, 60, |t| t.incoming && t.transferred >= 8 << 20).await;
    assert!(a.files.cancel(h));
    let t = wait_transfer(&mut b.transfers, 20, |t| t.incoming && t.state.is_finished()).await;
    assert_eq!(t.state, TransferState::Cancelled);
    let t = wait_transfer(&mut a.transfers, 20, |t| !t.incoming && t.state.is_finished()).await;
    assert_eq!(t.state, TransferState::Cancelled);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(part_files(&b.inbox).is_empty(), "partial file left behind");
    assert!(!b.inbox.join("cancel.bin").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hostile_names_and_collisions() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, mut b) = paired_pair(tmp.path()).await;
    let (src, data) = random_file(&tmp.path().join("src"), "x.bin", 1000);
    let peer = id_of(&b.engine);
    // Two files with the same name, one with a path-traversal name, one empty file.
    a.files.send_file(peer, "same.txt", std::fs::File::open(&src).unwrap()).unwrap();
    a.files.send_file(peer, "same.txt", std::fs::File::open(&src).unwrap()).unwrap();
    a.files.send_file(peer, "../../../escape.txt", std::fs::File::open(&src).unwrap()).unwrap();
    let (empty, _) = random_file(&tmp.path().join("src"), "empty", 0);
    a.files.send_file(peer, "empty.dat", std::fs::File::open(&empty).unwrap()).unwrap();
    let mut done = Vec::new();
    while done.len() < 4 {
        let t = wait_transfer(&mut b.transfers, 30, |t| t.incoming && t.state.is_finished()).await;
        assert_eq!(t.state, TransferState::Done, "{t:?}");
        done.push(t.location.unwrap());
    }
    for n in ["same.txt", "same (1).txt", "escape.txt"] {
        assert_eq!(std::fs::read(b.inbox.join(n)).unwrap(), data, "{n}");
    }
    assert_eq!(std::fs::read(b.inbox.join("empty.dat")).unwrap().len(), 0);
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(!tmp.path().join("bob").join("escape.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_feature_refuses_transfer() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut a, mut b) = paired_pair(tmp.path()).await;
    let a_id = id_of(&a.engine).to_hex();
    let b_id = id_of(&b.engine).to_hex();
    b.engine.set_plugin_enabled(&a_id, anybridge_files::PLUGIN_ID, false).unwrap();
    // Wait until alice sees the feature gone. Usually a PeerUpdated, but if the session is
    // swapped by tie-breaking right after pairing, alice learns it from the new session's
    // hello instead (a PeerConnected), so watch the result rather than one event kind.
    let off = |a: &Node| {
        a.engine.peers().iter().any(|p| p.peer_id == b_id && p.connected && !p.features.iter().any(|f| f == anybridge_files::PLUGIN_ID))
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        while !off(&a) {
            let _ = tokio::time::timeout(Duration::from_millis(200), a.events.recv()).await;
        }
    })
    .await
    .expect("alice never saw the feature switched off");
    let (src, _) = random_file(&tmp.path().join("src"), "no.bin", 1000);
    a.files.send_file(id_of(&b.engine), "no.bin", std::fs::File::open(&src).unwrap()).unwrap();
    let t = wait_transfer(&mut a.transfers, 30, |t| t.state.is_finished()).await;
    assert_eq!(t.state, TransferState::Failed);
    assert!(!b.inbox.join("no.bin").exists());
    let _ = &mut b.transfers;
}
