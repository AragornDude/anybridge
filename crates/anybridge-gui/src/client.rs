//! Talking to anybridged over its Unix socket. Every call opens its own short connection and
//! runs on a worker thread, so the GTK main loop never blocks; events arrive on a dedicated
//! watch connection that reconnects by itself.

use anybridge_linux::ipc::{Request, Response};
use anybridge_linux::paths;
use gtk::gio;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Nearby pairing can wait up to two minutes for the other person to confirm.
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

pub fn call_blocking(req: &Request) -> Result<Value, String> {
    let path = paths::socket_path().map_err(|e| e.to_string())?;
    let mut s = UnixStream::connect(&path).map_err(|_| "anybridged is not running".to_string())?;
    s.set_read_timeout(Some(CALL_TIMEOUT)).ok();
    let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    line.push('\n');
    s.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut r = BufReader::new(s);
    let mut resp = String::new();
    r.read_line(&mut resp).map_err(|e| e.to_string())?;
    if resp.is_empty() {
        return Err("anybridged closed the connection".into());
    }
    let resp: Response = serde_json::from_str(&resp).map_err(|e| e.to_string())?;
    if resp.ok {
        Ok(resp.data)
    } else {
        let err = resp.error.unwrap_or_default();
        if err.contains("unknown variant") {
            return Err("anybridged is older than this app; restart it: systemctl --user restart anybridged".into());
        }
        Err(err)
    }
}

/// Run a request off the main thread.
pub async fn call(req: Request) -> Result<Value, String> {
    gio::spawn_blocking(move || call_blocking(&req)).await.unwrap_or_else(|_| Err("internal error".into()))
}

pub enum WatchMsg {
    Up,
    Down,
    Event(Value),
}

/// Stream daemon events into the main loop for the life of the process.
pub fn spawn_watch(tx: async_channel::Sender<WatchMsg>) {
    std::thread::Builder::new()
        .name("anybridge-watch".into())
        .spawn(move || {
            let mut up = None;
            loop {
                let ok = watch_once(&tx, &mut up);
                if !ok && up != Some(false) {
                    up = Some(false);
                    if tx.send_blocking(WatchMsg::Down).is_err() {
                        return;
                    }
                }
                if tx.is_closed() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .expect("spawn watch thread");
}

fn watch_once(tx: &async_channel::Sender<WatchMsg>, up: &mut Option<bool>) -> bool {
    let Ok(path) = paths::socket_path() else { return false };
    let Ok(mut s) = UnixStream::connect(&path) else { return false };
    if s.write_all(b"{\"cmd\":\"watch\"}\n").is_err() {
        return false;
    }
    let mut lines = BufReader::new(s).lines();
    match lines.next() {
        Some(Ok(l)) if l.contains("\"ok\":true") => {}
        _ => return false,
    }
    *up = Some(true);
    if tx.send_blocking(WatchMsg::Up).is_err() {
        return true;
    }
    for l in lines {
        let Ok(l) = l else { break };
        if let Ok(v) = serde_json::from_str::<Value>(&l)
            && tx.send_blocking(WatchMsg::Event(v)).is_err()
        {
            return true;
        }
    }
    false
}
