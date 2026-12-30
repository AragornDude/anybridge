//! Control-plane messages (CBOR). Unknown fields are ignored and missing optional fields
//! default, so peers on different minor versions interoperate.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    Hello(Hello),
    Heartbeat { n: u64 },
    HeartbeatAck { n: u64 },
    Envelope(Envelope),
    ManifestUpdate { manifest: Manifest },
    /// Key for datagrams *to* the sender of this message (see `datagram`). Only ever sent
    /// inside the encrypted session.
    DatagramOffer {
        #[serde(with = "serde_bytes")]
        conn_id: Vec<u8>,
        #[serde(with = "serde_bytes")]
        key: Vec<u8>,
        udp_port: u16,
    },
    /// Our reachable addresses changed (e.g. joined Wi-Fi while connected over Bluetooth).
    EndpointsUpdate { endpoints: Endpoints },
    Unpair {},
    Bye { reason: String },
    PairInfo(PairInfo),
    PairAck {},
    /// Nearby pairing: initiator's commitment to its nonce.
    SasCommit {
        name: String,
        #[serde(with = "serde_bytes")]
        commitment: Vec<u8>,
    },
    /// Nearby pairing: responder's nonce.
    SasNonce {
        name: String,
        #[serde(with = "serde_bytes")]
        nonce: Vec<u8>,
    },
    /// Nearby pairing: initiator reveals its nonce.
    SasReveal {
        #[serde(with = "serde_bytes")]
        nonce: Vec<u8>,
    },
    /// Nearby pairing: the local user's verdict on the code.
    SasConfirm { accept: bool },
}

impl Message {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        ciborium::into_writer(self, &mut out).map_err(|e| Error::protocol(format!("encode: {e}")))?;
        if out.len() > crate::wire::MAX_CONTROL_BODY {
            return Err(Error::protocol("control message too large"));
        }
        Ok(out)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        ciborium::from_reader(data).map_err(|e| Error::protocol(format!("decode: {e}")))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Hello {
    pub protocol: u32,
    pub name: String,
    pub manifest: Manifest,
    #[serde(default)]
    pub endpoints: Endpoints,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoints {
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub addrs: Vec<IpAddr>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub plugins: BTreeMap<String, PluginCap>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PluginCap {
    pub versions: Vec<u32>,
    pub direction: Direction,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Both,
    SendOnly,
    ReceiveOnly,
}

impl Direction {
    pub fn can_send(self) -> bool {
        matches!(self, Direction::Both | Direction::SendOnly)
    }
    pub fn can_receive(self) -> bool {
        matches!(self, Direction::Both | Direction::ReceiveOnly)
    }
}

/// What a negotiated plugin may do on this session, from the local side's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePlugin {
    pub version: u32,
    pub can_send: bool,
    pub can_receive: bool,
}

/// For each plugin present in both manifests, pick the highest common version and the
/// directions that are actually usable. Plugins with no common version or no usable
/// direction are disabled for this session only.
pub fn negotiate(local: &Manifest, remote: &Manifest) -> BTreeMap<String, ActivePlugin> {
    let mut out = BTreeMap::new();
    for (id, l) in &local.plugins {
        let Some(r) = remote.plugins.get(id) else { continue };
        let Some(version) = l.versions.iter().filter(|v| r.versions.contains(v)).max().copied() else {
            continue;
        };
        let can_send = l.direction.can_send() && r.direction.can_receive();
        let can_receive = l.direction.can_receive() && r.direction.can_send();
        if can_send || can_receive {
            out.insert(id.clone(), ActivePlugin { version, can_send, can_receive });
        }
    }
    out
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Envelope {
    pub plugin: String,
    pub version: u32,
    pub msg_type: String,
    pub seq: u64,
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PairInfo {
    pub name: String,
    #[serde(with = "serde_bytes")]
    pub beacon_key: Vec<u8>,
    #[serde(default)]
    pub endpoints: Endpoints,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(versions: &[u32], direction: Direction) -> PluginCap {
        PluginCap { versions: versions.to_vec(), direction }
    }

    #[test]
    fn negotiation_picks_highest_common_version() {
        let mut l = Manifest::default();
        l.plugins.insert("a".into(), cap(&[1, 2, 3], Direction::Both));
        l.plugins.insert("b".into(), cap(&[1], Direction::SendOnly));
        l.plugins.insert("c".into(), cap(&[4], Direction::Both));
        l.plugins.insert("d".into(), cap(&[1], Direction::SendOnly));
        let mut r = Manifest::default();
        r.plugins.insert("a".into(), cap(&[2, 3, 9], Direction::Both));
        r.plugins.insert("b".into(), cap(&[1], Direction::ReceiveOnly));
        r.plugins.insert("c".into(), cap(&[5], Direction::Both));
        r.plugins.insert("d".into(), cap(&[1], Direction::SendOnly));
        let n = negotiate(&l, &r);
        assert_eq!(n["a"], ActivePlugin { version: 3, can_send: true, can_receive: true });
        assert_eq!(n["b"], ActivePlugin { version: 1, can_send: true, can_receive: false });
        assert!(!n.contains_key("c"), "no common version");
        assert!(!n.contains_key("d"), "send_only on both sides is useless");
    }

    #[test]
    fn roundtrip_and_unknown_fields() {
        let m = Message::Envelope(Envelope {
            plugin: "core.ping".into(),
            version: 1,
            msg_type: "ping".into(),
            seq: 7,
            payload: vec![1, 2, 3],
        });
        let enc = m.encode().unwrap();
        assert!(matches!(Message::decode(&enc).unwrap(), Message::Envelope(e) if e.payload == vec![1,2,3]));

        // A future peer adds a field: must still decode.
        let v = ciborium::Value::Map(vec![(
            ciborium::Value::Text("heartbeat".into()),
            ciborium::Value::Map(vec![
                (ciborium::Value::Text("n".into()), ciborium::Value::Integer(5.into())),
                (ciborium::Value::Text("future".into()), ciborium::Value::Bool(true)),
            ]),
        )]);
        let mut buf = Vec::new();
        ciborium::into_writer(&v, &mut buf).unwrap();
        assert!(matches!(Message::decode(&buf).unwrap(), Message::Heartbeat { n: 5 }));
    }
}
