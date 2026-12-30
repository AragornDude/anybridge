//! Trust store: the set of paired peers, persisted as owner-only JSON.

use crate::error::{Error, Result};
use crate::identity::{DeviceId, KEY_LEN};
use crate::messages::Endpoints;
use crate::storage::write_atomic;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use zeroize::Zeroizing;

const TRUST_FILE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acl {
    pub allow_send: bool,
    pub allow_receive: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct PeerRecordFile {
    device_id: String,
    public_key: String,
    name: String,
    paired_at: u64,
    beacon_key: String,
    #[serde(default)]
    endpoints: Endpoints,
    #[serde(default)]
    plugin_acls: BTreeMap<String, Acl>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct TrustFile {
    version: u32,
    peers: Vec<PeerRecordFile>,
}

#[derive(Clone)]
pub struct Peer {
    pub id: DeviceId,
    pub public_key: [u8; KEY_LEN],
    pub name: String,
    pub paired_at: u64,
    pub beacon_key: Zeroizing<[u8; 32]>,
    pub endpoints: Endpoints,
    pub plugin_acls: BTreeMap<String, Acl>,
    /// Plugins negotiated on the last session (so hosts can offer features while offline).
    pub features: Vec<String>,
}

pub struct TrustStore {
    path: PathBuf,
    peers: HashMap<DeviceId, Peer>,
}

impl TrustStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        let mut peers = HashMap::new();
        match std::fs::read(&path) {
            Ok(data) => {
                let file: TrustFile = serde_json::from_slice(&data)
                    .map_err(|e| Error::Storage(format!("trust store is corrupt: {e}")))?;
                if file.version != TRUST_FILE_VERSION {
                    return Err(Error::Storage(format!("unsupported trust store version {}", file.version)));
                }
                for rec in file.peers {
                    match Self::parse_record(rec) {
                        Ok(p) => {
                            peers.insert(p.id, p);
                        }
                        Err(e) => tracing::error!("skipping invalid trust store entry: {e}"),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(Self { path, peers })
    }

    fn parse_record(rec: PeerRecordFile) -> Result<Peer> {
        let pk: [u8; KEY_LEN] = B64
            .decode(&rec.public_key)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| Error::Storage("bad public key".into()))?;
        let id = DeviceId::from_public_key(&pk);
        // The device id is derived; a mismatch means tampering or corruption.
        if id.to_hex() != rec.device_id {
            return Err(Error::Storage(format!("device id mismatch for {}", rec.name)));
        }
        let bk: [u8; 32] = B64
            .decode(&rec.beacon_key)
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| Error::Storage("bad beacon key".into()))?;
        Ok(Peer {
            id,
            public_key: pk,
            name: rec.name,
            paired_at: rec.paired_at,
            beacon_key: Zeroizing::new(bk),
            endpoints: rec.endpoints,
            plugin_acls: rec.plugin_acls,
            features: rec.features,
        })
    }

    fn save(&self) -> Result<()> {
        let mut peers: Vec<_> = self
            .peers
            .values()
            .map(|p| PeerRecordFile {
                device_id: p.id.to_hex(),
                public_key: B64.encode(p.public_key),
                name: p.name.clone(),
                paired_at: p.paired_at,
                beacon_key: B64.encode(&p.beacon_key[..]),
                endpoints: p.endpoints.clone(),
                plugin_acls: p.plugin_acls.clone(),
                features: p.features.clone(),
            })
            .collect();
        peers.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        let data = serde_json::to_vec_pretty(&TrustFile { version: TRUST_FILE_VERSION, peers })
            .map_err(|e| Error::Storage(e.to_string()))?;
        write_atomic(&self.path, &data)
    }

    pub fn get(&self, id: &DeviceId) -> Option<&Peer> {
        self.peers.get(id)
    }

    pub fn contains(&self, id: &DeviceId) -> bool {
        self.peers.contains_key(id)
    }

    pub fn all(&self) -> impl Iterator<Item = &Peer> {
        self.peers.values()
    }

    pub fn upsert(&mut self, peer: Peer) -> Result<()> {
        let id = peer.id;
        let prev = self.peers.insert(id, peer);
        if let Err(e) = self.save() {
            // Keep memory consistent with disk.
            match prev {
                Some(p) => {
                    self.peers.insert(id, p);
                }
                None => {
                    self.peers.remove(&id);
                }
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &DeviceId) -> Result<Option<Peer>> {
        let removed = self.peers.remove(id);
        if removed.is_some() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Set a per-device ACL for one plugin.
    pub fn set_acl(&mut self, id: &DeviceId, plugin: &str, acl: Acl) -> Result<()> {
        let p = self.peers.get_mut(id).ok_or_else(|| Error::NotFound("no such paired device".into()))?;
        let prev = p.plugin_acls.insert(plugin.to_string(), acl);
        if let Err(e) = self.save() {
            let p = self.peers.get_mut(id).expect("present");
            match prev {
                Some(a) => p.plugin_acls.insert(plugin.to_string(), a),
                None => p.plugin_acls.remove(plugin),
            };
            return Err(e);
        }
        Ok(())
    }

    pub fn update_features(&mut self, id: &DeviceId, features: Vec<String>) -> Result<()> {
        let Some(p) = self.peers.get_mut(id) else { return Ok(()) };
        if p.features == features {
            return Ok(());
        }
        p.features = features;
        self.save()
    }

    pub fn update_endpoints(&mut self, id: &DeviceId, endpoints: &Endpoints) -> Result<()> {
        let Some(p) = self.peers.get_mut(id) else { return Ok(()) };
        if endpoints.port == 0 || &p.endpoints == endpoints {
            return Ok(());
        }
        p.endpoints = endpoints.clone();
        self.save()
    }

    /// Update a peer's name/endpoints from its Hello. Only writes when something changed.
    pub fn update_seen(&mut self, id: &DeviceId, name: &str, endpoints: &Endpoints) -> Result<()> {
        let Some(p) = self.peers.get_mut(id) else { return Ok(()) };
        let name = sanitize_name(name);
        let changed = p.name != name || (&p.endpoints != endpoints && endpoints.port != 0);
        if !changed {
            return Ok(());
        }
        p.name = name;
        if endpoints.port != 0 {
            p.endpoints = endpoints.clone();
        }
        self.save()
    }
}

/// Peer-supplied display names: printable, single line, bounded.
pub fn sanitize_name(name: &str) -> String {
    let s: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let s = s.trim().to_string();
    if s.is_empty() { "Unnamed device".into() } else { s }
}
