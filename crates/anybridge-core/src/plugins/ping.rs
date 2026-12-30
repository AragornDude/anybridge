//! `core.ping`: send a short message that the other device shows as a notification.

use super::{Plugin, PluginCtx};
use crate::engine::Event;
use crate::error::{Error, Result};
use crate::identity::DeviceId;
use crate::messages::Direction;
use crate::trust::Acl;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const ID: &str = "core.ping";
pub const VERSION: u32 = 1;
pub const MSG_PING: &str = "ping";
pub const MAX_MESSAGE_CHARS: usize = 200;

const RATE_WINDOW: Duration = Duration::from_secs(10);
const RATE_MAX: usize = 5;

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct PingPayload {
    #[serde(default)]
    pub message: Option<String>,
}

pub fn encode(message: Option<&str>) -> Result<Vec<u8>> {
    let p = PingPayload { message: message.map(sanitize).filter(|m| !m.is_empty()) };
    let mut out = Vec::new();
    ciborium::into_writer(&p, &mut out).map_err(|e| Error::protocol(e.to_string()))?;
    Ok(out)
}

/// Single line, no control characters, bounded length.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .take(MAX_MESSAGE_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

#[derive(Default)]
pub struct PingPlugin {
    recent: Mutex<HashMap<DeviceId, Vec<Instant>>>,
}

impl PingPlugin {
    fn allow(&self, peer: DeviceId) -> bool {
        let mut map = self.recent.lock().expect("ping rate lock");
        let now = Instant::now();
        let v = map.entry(peer).or_default();
        v.retain(|t| now.duration_since(*t) < RATE_WINDOW);
        if v.len() >= RATE_MAX {
            return false;
        }
        v.push(now);
        true
    }
}

impl Plugin for PingPlugin {
    fn id(&self) -> &'static str {
        ID
    }
    fn versions(&self) -> &'static [u32] {
        &[VERSION]
    }
    fn direction(&self) -> Direction {
        Direction::Both
    }
    fn default_acl(&self) -> Acl {
        Acl { allow_send: true, allow_receive: true }
    }

    fn handle(&self, ctx: &PluginCtx, _version: u32, msg_type: &str, payload: &[u8]) -> Result<()> {
        if msg_type != MSG_PING {
            tracing::debug!("core.ping: ignoring unknown msg_type {msg_type:?}");
            return Ok(());
        }
        if !self.allow(ctx.peer) {
            tracing::warn!("core.ping: rate limit exceeded by {}", ctx.peer.short());
            return Ok(());
        }
        let p: PingPayload = ciborium::from_reader(payload).map_err(|e| Error::protocol(e.to_string()))?;
        ctx.emit(Event::PingReceived {
            peer_id: ctx.peer.to_hex(),
            name: ctx.peer_name.clone(),
            message: p.message.as_deref().map(sanitize).filter(|m| !m.is_empty()),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize("hi\nthere\u{7}"), "hi there");
        assert_eq!(sanitize(&"x".repeat(500)).len(), MAX_MESSAGE_CHARS);
    }
}
