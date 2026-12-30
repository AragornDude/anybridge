//! Tier-1 (in-process) plugin interface.
//!
//! The engine is agnostic to what plugins do: it negotiates versions, enforces per-peer ACLs,
//! routes envelopes, and isolates panics. Plugins turn payloads into host [`Event`]s.

pub mod ping;

pub use crate::engine::PluginHost;
use crate::engine::{Event, EventSink};
use crate::error::Result;
use crate::identity::DeviceId;
use crate::messages::Direction;
use crate::trust::Acl;
use std::sync::Arc;

pub struct PluginCtx {
    pub peer: DeviceId,
    pub peer_name: String,
    pub sink: Arc<dyn EventSink>,
}

impl PluginCtx {
    pub fn emit(&self, ev: Event) {
        self.sink.on_event(ev);
    }
}

pub trait Plugin: Send + Sync + 'static {
    /// Reverse-DNS style id. The `core.` namespace is reserved for built-ins.
    fn id(&self) -> &'static str;
    fn versions(&self) -> &'static [u32];
    fn direction(&self) -> Direction;
    /// ACL applied to peers that have no explicit entry.
    fn default_acl(&self) -> Acl;
    /// Handle one inbound envelope. Runs on its own task; a panic marks the plugin faulted.
    fn handle(&self, ctx: &PluginCtx, version: u32, msg_type: &str, payload: &[u8]) -> Result<()>;
    /// Datagram channel this plugin owns (see `datagram::CHANNEL_*`), if any.
    fn datagram_channel(&self) -> Option<u8> {
        None
    }
    /// Handle one inbound datagram. Called on the network receive path: must be quick and
    /// must not block (hand the data to your own thread/queue). A panic faults the plugin.
    fn handle_datagram(&self, _ctx: &PluginCtx, _payload: &[u8]) {}
    /// Stream channel this plugin owns (see `STREAM_*`), if any. Stream records are
    /// ordered and reliable within one session, and the sender feels backpressure.
    fn stream_channel(&self) -> Option<u8> {
        None
    }
    /// Handle one inbound stream record from session `session_id`. Called in order on the
    /// network receive path: must be quick and must not block. A panic faults the plugin.
    fn handle_stream(&self, _ctx: &PluginCtx, _session_id: u64, _payload: Vec<u8>) {}
    /// A stream plugin's view of connectivity: `Some(id)` when a new session to the peer is
    /// ready (first connection, reconnection or a switch to another transport — data queued
    /// on the old session may have been lost), `None` when the peer disconnected.
    fn session_changed(&self, _ctx: &PluginCtx, _session_id: Option<u64>) {}
    /// Called once, when the engine is created, with a handle for sending.
    fn attach(&self, _host: PluginHost) {}
}

/// Stream channel used by `core.files`.
pub const STREAM_FILES: u8 = 1;

/// A plugin with no in-process behaviour: it only advertises a capability so negotiation
/// succeeds, while the work happens elsewhere (e.g. a helper process on the sending side).
pub struct Capability {
    pub id: &'static str,
    pub versions: &'static [u32],
    pub direction: Direction,
    pub acl: Acl,
    pub channel: Option<u8>,
}

impl Plugin for Capability {
    fn id(&self) -> &'static str {
        self.id
    }
    fn versions(&self) -> &'static [u32] {
        self.versions
    }
    fn direction(&self) -> Direction {
        self.direction
    }
    fn default_acl(&self) -> Acl {
        self.acl
    }
    fn handle(&self, _ctx: &PluginCtx, _version: u32, _msg_type: &str, _payload: &[u8]) -> Result<()> {
        Ok(())
    }
    fn datagram_channel(&self) -> Option<u8> {
        self.channel
    }
}
