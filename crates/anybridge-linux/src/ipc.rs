//! Local IPC: newline-delimited JSON over a Unix socket that only the owning user can open.

use serde::{Deserialize, Serialize};

/// Requests are bounded so a misbehaving local client cannot exhaust memory.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    Peers,
    PairStart,
    PairCancel,
    PairJoin { uri: String },
    Ping { peer: String, message: Option<String> },
    Unpair { peer: String },
    /// Open the nearby-pairing window (advertise + discover for 120 s).
    NearbyStart,
    NearbyStop,
    NearbyList,
    /// Pair with a nearby device (id or unique name). Blocks until done.
    PairNearby { device: String },
    /// Answer a code-comparison prompt.
    SasConfirm { request_id: u64, accept: bool },
    /// Switch this connection to a stream of events (one JSON object per line).
    Watch,
    /// Feature switches for a paired device.
    Features { peer: String },
    SetFeature { peer: String, feature: String, enabled: bool },
    /// Best-effort real-time datagram for a plugin (base64 payload). No response is sent.
    SendDatagram { peer: String, plugin: String, data: String },
    /// Reliable plugin message (base64 payload).
    SendMessage { peer: String, plugin: String, msg_type: String, data: String },
    /// Queue files (absolute paths) for sending; returns their transfer ids.
    SendFiles { peer: String, paths: Vec<String> },
    /// Active and recent file transfers.
    Transfers,
    CancelTransfer { id: u64 },
    /// Forget finished transfers.
    ClearTransfers,
    /// Daemon settings (currently: where received files go).
    GetConfig,
    SetDownloadDir { path: String },
    /// Wi-Fi / Bluetooth state (`on`, `off`, `blocked`, `absent`).
    Radios,
    /// Switch a radio (`wifi` or `bluetooth`) on. There is intentionally no "off".
    EnableRadio { radio: String },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(data: impl Serialize) -> Self {
        Response { ok: true, data: serde_json::to_value(data).unwrap_or(serde_json::Value::Null), error: None }
    }
    pub fn err(e: impl std::fmt::Display) -> Self {
        Response { ok: false, data: serde_json::Value::Null, error: Some(e.to_string()) }
    }
}
