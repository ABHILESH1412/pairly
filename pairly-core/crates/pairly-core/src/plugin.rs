//! Feature plugins. Packets are routed to the plugin that declared their type in
//! [`Plugin::incoming`]; a plugin may only send types the peer declared it can handle.

use std::sync::Arc;

use async_trait::async_trait;
use pairly_crypto::DeviceId;
use pairly_proto::Envelope;
use pairly_proto::packets::Identity;

use crate::platform::{PeerInfo, Platform};
use crate::session::{Flow, OutboundPacket, Session};
use crate::{CoreError, Result};

#[async_trait]
pub trait Plugin: Send + Sync + 'static {
    fn id(&self) -> &'static str;
    /// Packet types this plugin handles.
    fn incoming(&self) -> &'static [&'static str];
    /// Packet types this plugin may send.
    fn outgoing(&self) -> &'static [&'static str];

    async fn on_connected(&self, _ctx: &PluginCtx) {}
    async fn on_packet(&self, ctx: &PluginCtx, packet: Envelope);
    /// The link is gone, often just for a moment: the device may be back on another one.
    async fn on_disconnected(&self, _peer: DeviceId) {}
    /// The device was unpaired or paused: it won't be back by itself.
    async fn on_removed(&self, peer: DeviceId) {
        self.on_disconnected(peer).await;
    }
}

/// A plugin's handle on one connected peer.
#[derive(Clone)]
pub struct PluginCtx {
    pub(crate) peer: DeviceId,
    pub(crate) identity: Arc<Identity>,
    pub(crate) session: Arc<Session>,
    pub(crate) platform: Arc<dyn Platform>,
}

impl PluginCtx {
    pub fn peer(&self) -> DeviceId {
        self.peer
    }

    /// Whether `other` is a link to the same run of the peer's Pairly: it wasn't restarted in
    /// between, nor were we unpaired or paused there, so it still knows what the two were doing.
    pub fn same_run(&self, other: &Self) -> bool {
        self.peer == other.peer && self.identity.session_nonce == other.identity.session_nonce
    }

    /// The link the session is on right now (`None` while reconnecting).
    pub fn transport(&self) -> Option<crate::TransportKind> {
        self.session.transport()
    }

    /// Tells that link from the ones before and after it: what was queued for one of those and
    /// isn't resent is lost.
    pub fn link_number(&self) -> u64 {
        self.session.generation()
    }

    pub fn peer_name(&self) -> &str {
        &self.identity.name
    }

    pub fn peer_info(&self) -> PeerInfo {
        PeerInfo {
            id: self.peer,
            name: self.identity.name.clone(),
        }
    }

    pub fn platform(&self) -> &Arc<dyn Platform> {
        &self.platform
    }

    pub fn peer_accepts(&self, ty: &str) -> bool {
        accepts(&self.identity, ty)
    }

    /// How many packets of `priority` are waiting to be written to the peer.
    pub fn queued(&self, priority: crate::Priority) -> usize {
        self.session.queued(priority)
    }

    /// How the link copes with what's sent over it, checked `every` so often (see
    /// [`Session::flow`]).
    pub fn flow(&self, every: std::time::Duration) -> Option<Flow> {
        self.session.flow(every)
    }

    /// Forget the unreliable packets of `priority` still waiting for the peer.
    pub fn drop_unreliable(&self, priority: crate::Priority) {
        self.session.drop_unreliable(priority);
    }

    /// Queue a packet to the peer. Returns its id, or `None` if it was unreliable and dropped.
    pub fn send(&self, packet: OutboundPacket) -> Result<Option<u64>> {
        if !self.peer_accepts(&packet.ty) {
            return Err(CoreError::Unsupported(packet.ty));
        }
        self.session.send(packet)
    }
}

pub(crate) fn accepts(identity: &Identity, ty: &str) -> bool {
    identity.incoming.iter().any(|t| t == ty)
}
