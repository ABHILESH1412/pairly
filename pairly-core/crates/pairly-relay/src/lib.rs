//! Blind relay: pairs two QUIC streams that join the same opaque room and pipes bytes between
//! them. It never sees device identities, keys or plaintext (see
//! `pairly_transport_relay::proto` for the protocol).
#![forbid(unsafe_code)]

mod hub;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pairly_transport_relay::proto::{self, Join, Role};
use pairly_transport_relay::tls;
use tokio::task::JoinHandle;
use tracing::{debug, info};

use crate::hub::Hub;

/// Connections from one address before its next ones must show that they receive there. Else
/// someone could use up another address's share with packets that only claim to be from it.
const UNPROVEN_CONNS: usize = 4;
/// How long a new stream may take to say what it wants.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Accepted access tokens. Empty: anyone who has the address may use the relay.
    pub tokens: Vec<String>,
    pub max_conns_per_ip: usize,
    /// Rooms one connection (one device) may listen in.
    pub max_rooms_per_conn: usize,
    /// Per pipe and direction, in bytes per second. `None`: unlimited.
    pub rate_limit: Option<u64>,
}

impl Config {
    pub fn new(listen: SocketAddr) -> Self {
        Self {
            listen,
            tokens: Vec::new(),
            max_conns_per_ip: 32,
            max_rooms_per_conn: 64,
            rate_limit: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Stats {
    pub connections: AtomicU64,
    pub connections_total: AtomicU64,
    pub pipes: AtomicU64,
    pub pipes_total: AtomicU64,
    pub bytes: AtomicU64,
    pub denied: AtomicU64,
}

impl Stats {
    pub fn summary(&self) -> String {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "connections={} (total {}) pipes={} (total {}) relayed={} MB denied={}",
            get(&self.connections),
            get(&self.connections_total),
            get(&self.pipes),
            get(&self.pipes_total),
            get(&self.bytes) / 1_000_000,
            get(&self.denied),
        )
    }
}

pub struct Relay {
    endpoint: quinn::Endpoint,
    pin: [u8; 32],
    stats: Arc<Stats>,
    task: JoinHandle<()>,
}

/// The UDP socket to serve on. `[::]` takes IPv4 as well: Linux does that by default, Windows
/// only when asked.
fn bind(listen: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(
        Domain::for_address(listen),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    if listen.is_ipv6() && listen.ip().is_unspecified() {
        let _ = socket.set_only_v6(false);
    }
    socket.bind(&listen.into())?;
    Ok(socket.into())
}

impl Relay {
    /// Bind and start serving with the given certificate (`tls::generate_cert` makes one).
    pub fn start(config: Config, cert_der: Vec<u8>, key_der: Vec<u8>) -> anyhow::Result<Self> {
        let pin = tls::pin_of(&cert_der);
        let server =
            tls::server_config(cert_der, key_der, 512).map_err(anyhow::Error::from_boxed)?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(server),
            bind(config.listen)?,
            Arc::new(quinn::TokioRuntime),
        )?;
        let stats = Arc::new(Stats::default());
        let hub = Arc::new(Hub::new(config.rate_limit, stats.clone()));
        let task = tokio::spawn(accept_loop(
            endpoint.clone(),
            Arc::new(config),
            hub,
            stats.clone(),
        ));
        Ok(Self {
            endpoint,
            pin,
            stats,
            task,
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    pub fn pin(&self) -> [u8; 32] {
        self.pin
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub async fn shutdown(self) {
        self.task.abort();
        self.endpoint.close(0u32.into(), b"relay shutting down");
        // Give the close a moment to reach clients, but don't wait out the idle timeout for
        // ones that vanished without saying goodbye.
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
    }
}

/// Who a connection counts against. IPv6 hands every customer a whole /64: counting single
/// addresses would be no limit at all.
fn source(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !u128::from(u64::MAX)).into()),
        v4 => v4,
    }
}

/// Compare tokens in the same time wherever they differ, so timing doesn't give one away.
fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

async fn accept_loop(
    endpoint: quinn::Endpoint,
    config: Arc<Config>,
    hub: Arc<Hub>,
    stats: Arc<Stats>,
) {
    let per_ip: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::default();
    let mut next_id: u64 = 0;
    while let Some(incoming) = endpoint.accept().await {
        let ip = source(incoming.remote_address().ip());
        {
            let mut counts = per_ip.lock().unwrap_or_else(PoisonError::into_inner);
            let now = counts.get(&ip).copied().unwrap_or(0);
            if now >= UNPROVEN_CONNS && !incoming.remote_address_validated() {
                drop(counts);
                let _ = incoming.retry();
                continue;
            }
            let count = counts.entry(ip).or_default();
            if *count >= config.max_conns_per_ip {
                stats.denied.fetch_add(1, Ordering::Relaxed);
                debug!(%ip, "too many connections from this address");
                incoming.refuse();
                continue;
            }
            *count += 1;
        }
        next_id += 1;
        let (id, config, hub, stats, per_ip) = (
            next_id,
            config.clone(),
            hub.clone(),
            stats.clone(),
            per_ip.clone(),
        );
        tokio::spawn(async move {
            if let Ok(conn) = incoming.await {
                stats.connections.fetch_add(1, Ordering::Relaxed);
                stats.connections_total.fetch_add(1, Ordering::Relaxed);
                serve_conn(id, &conn, &config, &hub, &stats).await;
                hub.connection_closed(id);
                stats.connections.fetch_sub(1, Ordering::Relaxed);
            }
            let mut counts = per_ip.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(count) = counts.get_mut(&ip) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(&ip);
                }
            }
        });
    }
}

async fn serve_conn(
    id: u64,
    conn: &quinn::Connection,
    config: &Arc<Config>,
    hub: &Arc<Hub>,
    stats: &Arc<Stats>,
) {
    while let Ok((send, recv)) = conn.accept_bi().await {
        let (config, hub, stats) = (config.clone(), hub.clone(), stats.clone());
        tokio::spawn(async move {
            serve_stream(id, send, recv, &config, &hub, &stats).await;
        });
    }
}

async fn serve_stream(
    conn: u64,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    config: &Config,
    hub: &Arc<Hub>,
    stats: &Stats,
) {
    let join = match tokio::time::timeout(JOIN_TIMEOUT, Join::read(&mut recv)).await {
        Ok(Ok(join)) => join,
        _ => return,
    };
    let authorized = config.tokens.is_empty()
        || join
            .token
            .as_ref()
            .is_some_and(|t| config.tokens.iter().any(|ok| same_token(ok, t)));
    if !authorized {
        stats.denied.fetch_add(1, Ordering::Relaxed);
        let _ = send.write_all(&[proto::DENIED]).await;
        let _ = send.finish();
        return;
    }
    match join.role {
        Role::Listen => {
            if !hub.listen(conn, join.room, send, recv, config.max_rooms_per_conn) {
                stats.denied.fetch_add(1, Ordering::Relaxed);
            }
        }
        Role::Dial => hub.dial(conn, join.room, send, recv),
    }
}

/// Log a stats line every `interval` until cancelled.
pub async fn report_stats(stats: Arc<Stats>, interval: Duration) {
    let mut tick = tokio::time::interval(interval);
    tick.tick().await;
    loop {
        tick.tick().await;
        info!("{}", stats.summary());
    }
}

impl Relay {
    pub fn stats_handle(&self) -> Arc<Stats> {
        self.stats.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_counts_by_network() {
        let ip = |s: &str| source(s.parse().expect("an address"));
        assert_eq!(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9"));
        assert_ne!(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1"));
        assert_ne!(ip("192.0.2.1"), ip("192.0.2.2"));
        assert_eq!(ip("::ffff:192.0.2.1"), ip("192.0.2.1"));
    }

    #[test]
    fn tokens_compare() {
        assert!(same_token("abc", "abc"));
        assert!(!same_token("abc", "abd"));
        assert!(!same_token("abc", "ab"));
    }
}
