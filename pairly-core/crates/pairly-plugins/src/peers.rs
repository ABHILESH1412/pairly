//! Connected-peer bookkeeping shared by the plugins.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pairly_core::{CoreError, DeviceId, OutboundPacket, PluginCtx, Result};
use tokio::sync::oneshot;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The plugin contexts of currently connected peers.
#[derive(Default)]
pub(crate) struct Peers(Mutex<HashMap<DeviceId, PluginCtx>>);

impl Peers {
    /// Returns the one it replaces.
    pub fn insert(&self, ctx: &PluginCtx) -> Option<PluginCtx> {
        lock(&self.0).insert(ctx.peer(), ctx.clone())
    }

    pub fn remove(&self, peer: DeviceId) {
        lock(&self.0).remove(&peer);
    }

    pub fn ids(&self) -> Vec<DeviceId> {
        lock(&self.0).keys().copied().collect()
    }

    /// The link a connected peer is on.
    pub fn transport(&self, peer: DeviceId) -> Option<pairly_core::TransportKind> {
        lock(&self.0).get(&peer).and_then(PluginCtx::transport)
    }

    /// Tells that link from others (see [`PluginCtx::link_number`]).
    pub fn link_number(&self, peer: DeviceId) -> Option<u64> {
        lock(&self.0).get(&peer).map(PluginCtx::link_number)
    }

    /// How many packets of `priority` wait to be written to a connected peer.
    pub fn queued(&self, peer: DeviceId, priority: pairly_core::Priority) -> Option<usize> {
        lock(&self.0).get(&peer).map(|c| c.queued(priority))
    }

    /// How a connected peer's link copes (see [`PluginCtx::flow`]).
    pub fn flow(&self, peer: DeviceId, every: Duration) -> Option<pairly_core::Flow> {
        lock(&self.0).get(&peer).and_then(|c| c.flow(every))
    }

    /// Forget the unreliable packets of `priority` still waiting for a peer.
    pub fn drop_unreliable(&self, peer: DeviceId, priority: pairly_core::Priority) {
        if let Some(ctx) = lock(&self.0).get(&peer) {
            ctx.drop_unreliable(priority);
        }
    }

    pub fn name(&self, peer: DeviceId) -> Option<String> {
        lock(&self.0).get(&peer).map(|c| c.peer_name().to_owned())
    }

    /// Send to every connected peer that handles this packet type.
    pub fn broadcast(&self, packet: &OutboundPacket) {
        for ctx in lock(&self.0).values() {
            if ctx.peer_accepts(&packet.ty) {
                let _ = ctx.send(packet.clone());
            }
        }
    }

    pub fn send(&self, peer: DeviceId, packet: OutboundPacket) -> Result<()> {
        let ctx = lock(&self.0)
            .get(&peer)
            .cloned()
            .ok_or(CoreError::NotConnected(peer))?;
        ctx.send(packet)?;
        Ok(())
    }
}

/// Questions waiting for a peer's answer. Each is remembered with the device it went to, and
/// only that device can answer it: ids are easy to guess, and another paired device mustn't
/// pass off its answer (a file's contents, a list of messages) as this one's.
pub(crate) struct Requests<T> {
    next: AtomicU64,
    waiting: Mutex<HashMap<(DeviceId, u64), oneshot::Sender<T>>>,
}

impl<T> Default for Requests<T> {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(1),
            waiting: Mutex::default(),
        }
    }
}

/// Forgets a question when its asker stops waiting, however that happens (an answer, a
/// timeout, or the caller being cancelled).
struct Waiting<'a, T> {
    requests: &'a Requests<T>,
    key: (DeviceId, u64),
}

impl<T> Drop for Waiting<'_, T> {
    fn drop(&mut self) {
        lock(&self.requests.waiting).remove(&self.key);
    }
}

impl<T> Requests<T> {
    /// Send `peer` the packet `make` builds around a new request id, and wait for its answer.
    pub async fn ask(
        &self,
        peers: &Peers,
        peer: DeviceId,
        timeout: Duration,
        make: impl FnOnce(u64) -> Result<OutboundPacket>,
    ) -> Result<T> {
        let key = (peer, self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(key, tx);
        let _waiting = Waiting {
            requests: self,
            key,
        };
        peers.send(peer, make(key.1)?)?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| CoreError::Timeout)?
            .map_err(|_| CoreError::Closed)
    }

    /// `peer` answered request `req`. Ignored unless it's the one that was asked.
    pub fn answer(&self, peer: DeviceId, req: u64, answer: T) {
        if let Some(tx) = lock(&self.waiting).remove(&(peer, req)) {
            let _ = tx.send(answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DeviceId {
        pairly_crypto::IdentityKeypair::generate().device_id()
    }

    #[tokio::test]
    async fn only_the_device_asked_can_answer() {
        let requests = Requests::<&str>::default();
        let (asked, other) = (device(), device());
        let (tx, mut rx) = oneshot::channel();
        lock(&requests.waiting).insert((asked, 1), tx);
        requests.answer(other, 1, "forged");
        assert!(rx.try_recv().is_err(), "another device's answer is ignored");
        requests.answer(asked, 1, "real");
        assert_eq!(rx.await, Ok("real"));
    }

    #[tokio::test]
    async fn a_question_that_cant_be_sent_is_forgotten() {
        let requests = Requests::<()>::default();
        let peers = Peers::default();
        let ask = requests.ask(&peers, device(), Duration::from_secs(1), |_| {
            OutboundPacket::reliable(
                &crate::share::ShareFinished { transfer: 1 },
                pairly_core::Priority::Control,
            )
        });
        assert!(matches!(ask.await, Err(CoreError::NotConnected(_))));
        assert!(lock(&requests.waiting).is_empty());
    }
}
