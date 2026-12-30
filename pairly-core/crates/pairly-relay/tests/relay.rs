//! A real relay in-process, two nodes that pair on a (simulated) LAN, then lose it, meet on the
//! relay, and move back to the LAN when it returns: nothing lost or delivered twice.
//!
//! The same with the WebSocket relay (`pairly-relay-worker`), run locally with `wrangler dev`:
//!
//!   cd pairly-relay-worker && echo TOKEN=test-token > .dev.vars && npx wrangler dev
//!   PAIRLY_WS_RELAY=ws://test-token@127.0.0.1:8787 cargo test -p pairly-relay -- --ignored
#![allow(clippy::unwrap_used)] // test helpers

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pairly_core::memory::MemoryNetwork;
use pairly_core::{
    DeviceId, DeviceType, NodeConfig, NodeEvent, PairlyNode, PeerInfo, Platform, TransportKind,
};
use pairly_plugins::screen::{Quality, ScreenAction, ScreenHost, ScreenPlugin, ScreenStarted};
use pairly_relay::{Config, Relay};
use pairly_transport_relay::proto::{self, Join, RelayAddr, Role};
use pairly_transport_relay::{RelayConfig, RelayTransport, tls};
use tokio::sync::{broadcast, mpsc};

const TIMEOUT: Duration = Duration::from_secs(20);
const TOKEN: &str = "test-token";

struct Pings(Mutex<mpsc::UnboundedSender<String>>);

impl Platform for Pings {
    fn ping_received(&self, _: &PeerInfo, message: Option<&str>) {
        let _ = self
            .0
            .lock()
            .unwrap()
            .send(message.unwrap_or_default().to_owned());
    }
}

struct Side {
    node: PairlyNode,
    events: broadcast::Receiver<NodeEvent>,
    pings: mpsc::UnboundedReceiver<String>,
}

async fn start_relay() -> (Relay, String) {
    let (cert, key) = tls::generate_cert().unwrap();
    let mut config = Config::new("127.0.0.1:0".parse().unwrap());
    config.tokens = vec![TOKEN.into()];
    let relay = Relay::start(config, cert, key).unwrap();
    let addr = RelayAddr {
        host: "127.0.0.1".into(),
        port: relay.local_addr().unwrap().port(),
        pin: relay.pin(),
        token: Some(TOKEN.into()),
    };
    (relay, addr.to_string())
}

async fn start(net: &MemoryNetwork, name: &str, relay: Option<String>, phone: bool) -> Side {
    struct NoScreen;
    impl ScreenHost for NoScreen {}
    let screen = ScreenPlugin::new(Arc::new(NoScreen));
    start_with(net, name, relay, phone, screen).await
}

async fn start_with(
    net: &MemoryNetwork,
    name: &str,
    relay: Option<String>,
    phone: bool,
    screen: Arc<ScreenPlugin>,
) -> Side {
    let (tx, pings) = mpsc::unbounded_channel();
    let mut config = NodeConfig::new(
        name,
        if phone {
            DeviceType::Phone
        } else {
            DeviceType::Laptop
        },
    );
    config.relay = relay;
    config.reconnect_max_backoff = Duration::from_secs(2);
    let node = PairlyNode::builder(config)
        .transport(net.transport(name))
        .transport(RelayTransport::new(RelayConfig {
            only_when_needed: phone,
        }))
        .platform(Arc::new(Pings(Mutex::new(tx))))
        .plugin(Arc::new(pairly_plugins::ping::PingPlugin))
        .plugin(screen)
        .start()
        .await
        .unwrap();
    let events = node.subscribe();
    Side {
        node,
        events,
        pings,
    }
}

impl Side {
    async fn connected(&mut self, peer: DeviceId) -> TransportKind {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                if let Ok(NodeEvent::Connected { id, transport }) = self.events.recv().await
                    && id == peer
                {
                    return transport;
                }
            }
        })
        .await
        .expect("connected in time")
    }

    fn link(&self, peer: DeviceId) -> Option<TransportKind> {
        self.node
            .devices()
            .unwrap()
            .into_iter()
            .find(|d| d.id == peer)
            .and_then(|d| d.link)
    }

    async fn wait_link(&self, peer: DeviceId, want: TransportKind) {
        tokio::time::timeout(TIMEOUT, async {
            while self.link(peer) != Some(want) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("link {want:?} in time, have {:?}", self.link(peer)));
    }

    fn ping(&self, peer: DeviceId, msg: &str) {
        self.node
            .send(
                peer,
                pairly_plugins::ping::packet(Some(msg.into())).unwrap(),
            )
            .unwrap();
    }

    async fn expect_pings(&mut self, want: &[String]) {
        let mut got = Vec::new();
        while got.len() < want.len() {
            let p = tokio::time::timeout(TIMEOUT, self.pings.recv())
                .await
                .expect("ping in time")
                .unwrap();
            got.push(p);
        }
        got.sort();
        let mut want = want.to_vec();
        want.sort();
        assert_eq!(got, want);
        // ...and nothing twice.
        let extra = tokio::time::timeout(Duration::from_millis(500), self.pings.recv()).await;
        assert!(extra.is_err(), "duplicate delivery: {extra:?}");
    }
}

async fn pair(a: &mut Side, b: &mut Side) {
    let b_id = b.node.device_id();
    let a_id = a.node.device_id();
    while !a.node.devices().unwrap().iter().any(|d| d.id == b_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    a.node.request_pair(b_id).await.unwrap();
    for (side, peer) in [(&mut *a, b_id), (&mut *b, a_id)] {
        loop {
            if let NodeEvent::PairingRequested { .. } = side.events.recv().await.unwrap() {
                side.node.confirm_pair(peer, true).unwrap();
                break;
            }
        }
    }
    // Both sides: a test that drops the LAN right away must not beat `b`'s end of the session.
    assert_eq!(a.connected(b_id).await, TransportKind::Memory);
    assert_eq!(b.connected(a_id).await, TransportKind::Memory);
}

/// `TEST_LOG=debug cargo test -p pairly-relay` shows what the nodes do.
fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("TEST_LOG"))
        .with_test_writer()
        .try_init();
}

#[tokio::test(flavor = "multi_thread")]
async fn fails_over_to_the_relay_and_back() {
    init_logging();
    let (relay, relay_addr) = start_relay().await;
    fail_over_and_back(relay_addr).await;
    assert!(
        relay
            .stats()
            .bytes
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    );
    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a pairly-relay-worker: PAIRLY_WS_RELAY=ws://TOKEN@127.0.0.1:8787"]
async fn fails_over_to_the_websocket_relay_and_back() {
    init_logging();
    let relay = std::env::var("PAIRLY_WS_RELAY").expect("PAIRLY_WS_RELAY");
    fail_over_and_back(relay).await;
}

async fn fail_over_and_back(relay_addr: String) {
    let net = MemoryNetwork::new();
    // Only the PC is configured with the relay; the phone learns it while paired on the LAN.
    let mut pc = start(&net, "pc", Some(relay_addr), false).await;
    let mut phone = start(&net, "phone", None, true).await;
    pair(&mut pc, &mut phone).await;
    let (pc_id, phone_id) = (pc.node.device_id(), phone.node.device_id());

    // Leave home: the LAN disappears and both meet on the relay.
    net.set_reachable("phone", false).await;
    pc.wait_link(phone_id, TransportKind::Relay).await;
    phone.wait_link(pc_id, TransportKind::Relay).await;
    let over_relay: Vec<String> = (0..5).map(|i| format!("relay {i}")).collect();
    for m in &over_relay {
        pc.ping(phone_id, m);
    }
    phone.expect_pings(&over_relay).await;
    phone.ping(pc_id, "hello from mobile data");
    pc.expect_pings(&["hello from mobile data".into()]).await;

    // Back home: the LAN reappears and the session moves to it while messages are in flight.
    let switching: Vec<String> = (0..20).map(|i| format!("switch {i}")).collect();
    net.set_reachable("phone", true).await;
    for m in &switching {
        pc.ping(phone_id, m);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    pc.wait_link(phone_id, TransportKind::Memory).await;
    phone.wait_link(pc_id, TransportKind::Memory).await;
    phone.expect_pings(&switching).await;

    pc.node.shutdown().await;
    phone.node.shutdown().await;
}

/// Leaving home as it really happens: the phone's Wi-Fi goes away and its connection to the PC
/// just goes quiet; the PC isn't told. The phone hears about it from Android and both move to
/// the relay within seconds, not after the 45-second keepalive timeout.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_wifi_drop_moves_to_the_relay_quickly() {
    init_logging();
    let (relay, relay_addr) = start_relay().await;
    let net = MemoryNetwork::new();
    let mut pc = start(&net, "pc", Some(relay_addr), false).await;
    let mut phone = start(&net, "phone", None, true).await;
    pair(&mut pc, &mut phone).await;
    let (pc_id, phone_id) = (pc.node.device_id(), phone.node.device_id());

    let left = std::time::Instant::now();
    net.leave_silently("phone").await;
    // Android's network callback.
    phone.node.network_changed().await;
    phone.wait_link(pc_id, TransportKind::Relay).await;
    pc.wait_link(phone_id, TransportKind::Relay).await;
    let took = left.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");

    pc.ping(phone_id, "on the relay");
    phone.expect_pings(&["on the relay".into()]).await;
    phone.ping(pc_id, "back to you");
    pc.expect_pings(&["back to you".into()]).await;

    pc.node.shutdown().await;
    phone.node.shutdown().await;
    relay.shutdown().await;
}

/// A PC's screen watched over the internet on a phone that then comes home: the picture goes
/// on, at the resolution chosen for each network.
#[tokio::test(flavor = "multi_thread")]
async fn a_watched_screen_follows_the_link() {
    struct Shared(mpsc::UnboundedSender<Quality>);
    impl ScreenHost for Shared {
        fn start_sharing(&self, _: &PeerInfo, quality: Quality) -> Result<(), String> {
            self.0.send(quality).map_err(|e| e.to_string())
        }
    }
    struct Watching;
    impl ScreenHost for Watching {
        fn resolution(&self, internet: bool) -> Option<u16> {
            internet.then_some(480)
        }
    }
    init_logging();
    let (relay, relay_addr) = start_relay().await;
    let net = MemoryNetwork::new();
    let (tx, mut asked) = mpsc::unbounded_channel();
    let shared = ScreenPlugin::new(Arc::new(Shared(tx)));
    let watching = ScreenPlugin::new(Arc::new(Watching));
    let mut pc = start_with(&net, "pc", Some(relay_addr), false, shared.clone()).await;
    let mut phone = start_with(&net, "phone", None, true, watching.clone()).await;
    pair(&mut pc, &mut phone).await;
    let (pc_id, phone_id) = (pc.node.device_id(), phone.node.device_id());
    let mut next = async |when: &str| {
        let quality = tokio::time::timeout(TIMEOUT, asked.recv())
            .await
            .unwrap_or_else(|_| panic!("not asked {when}"))
            .unwrap();
        let (width, height) = quality.fit(1920, 1080);
        let screen = ScreenStarted {
            width,
            height,
            live: false,
            resizable: true,
        };
        shared.started(phone_id, screen).unwrap();
        quality
    };

    net.set_reachable("phone", false).await;
    pc.wait_link(phone_id, TransportKind::Relay).await;
    phone.wait_link(pc_id, TransportKind::Relay).await;
    watching.request(pc_id, ScreenAction::Start).unwrap();
    let (home, away) = (
        Quality::new(None, 1080, false),
        Quality::new(Some(480), 1080, true),
    );
    assert_eq!(next("at first").await, away);

    net.set_reachable("phone", true).await;
    assert_eq!(next("at home").await, home);

    pc.node.shutdown().await;
    phone.node.shutdown().await;
    relay.shutdown().await;
}

/// What `pairly-relay-worker` does with its rooms, over a slow connection: like Cloudflare, it
/// takes everything at once, however much is still waiting to be passed on.
mod slow_worker {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::time::Instant;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    type Outbox = UnboundedSender<Message>;

    #[derive(Default)]
    struct Rooms {
        /// Per room and member.
        listeners: HashMap<(String, String), Outbox>,
        /// The two ends of each call: who dialled, and who answered.
        calls: HashMap<String, [Option<Outbox>; 2]>,
    }

    enum Role {
        Listener,
        End(String, usize),
    }

    impl Rooms {
        fn join(&mut self, request: &Request, outbox: &Outbox) -> Result<Role, u16> {
            let mut path = request.uri().path().split('/').skip(2);
            let (role, room) = (path.next().ok_or(400_u16)?, path.next().ok_or(400_u16)?);
            let query: HashMap<_, _> = request
                .uri()
                .query()
                .unwrap_or_default()
                .split('&')
                .filter_map(|part| part.split_once('='))
                .collect();
            let member = *query.get("m").ok_or(400_u16)?;
            let other = self
                .listeners
                .iter()
                .find(|((r, m), _)| r == room && m != member)
                .map(|(_, outbox)| outbox.clone());
            match role {
                "listen" => {
                    let key = (room.to_owned(), member.to_owned());
                    self.listeners.insert(key, outbox.clone());
                    if let Some(other) = other {
                        let _ = other.send(Message::text("present"));
                        let _ = outbox.send(Message::text("present"));
                    }
                    Ok(Role::Listener)
                }
                "dial" => {
                    let other = other.ok_or(404_u16)?;
                    let call = format!("{:032x}", self.calls.len() + 1);
                    self.calls
                        .insert(call.clone(), [Some(outbox.clone()), None]);
                    let _ = other.send(Message::text(format!("call {call}")));
                    Ok(Role::End(call, 0))
                }
                _ => {
                    let call = *query.get("call").ok_or(400_u16)?;
                    let ends = self.calls.get_mut(call).ok_or(410_u16)?;
                    ends[1] = Some(outbox.clone());
                    for end in ends.iter().flatten() {
                        let _ = end.send(Message::text("matched"));
                    }
                    Ok(Role::End(call.to_owned(), 1))
                }
            }
        }
    }

    /// Passes on `kbit` kilobits a second on each connection; returns its address.
    pub async fn start(kbit: f64) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let rooms = Arc::new(Mutex::new(Rooms::default()));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(serve(rooms.clone(), tcp, kbit));
            }
        });
        format!("ws://{}@127.0.0.1:{port}", super::TOKEN)
    }

    async fn serve(rooms: Arc<Mutex<Rooms>>, tcp: TcpStream, kbit: f64) {
        let (outbox, waiting) = unbounded_channel();
        let mut role = None;
        #[allow(clippy::result_large_err)] // what the library asks for
        let joining = |request: &Request, response: Response| match rooms
            .lock()
            .unwrap()
            .join(request, &outbox)
        {
            Ok(joined) => {
                role = Some(joined);
                Ok(response)
            }
            Err(status) => {
                let mut refusal = ErrorResponse::new(None);
                *refusal.status_mut() = status.try_into().unwrap();
                Err(refusal)
            }
        };
        let Ok(ws) = tokio_tungstenite::accept_hdr_async(tcp, joining).await else {
            return;
        };
        let (sink, mut stream) = ws.split();
        tokio::spawn(pass_on(sink, waiting, kbit));
        while let Some(Ok(message)) = stream.next().await {
            if let Some(Role::End(call, end)) = &role
                && message.is_binary()
                && let Some(peer) = &rooms.lock().unwrap().calls[call][1 - end]
            {
                let _ = peer.send(message);
            }
        }
    }

    async fn pass_on(
        mut sink: impl SinkExt<Message> + Unpin,
        mut waiting: UnboundedReceiver<Message>,
        kbit: f64,
    ) {
        let mut free = Instant::now();
        while let Some(message) = waiting.recv().await {
            let takes = Duration::from_secs_f64(message.len() as f64 / 125.0 / kbit);
            free = free.max(Instant::now()) + takes;
            tokio::time::sleep_until(free).await;
            if sink.send(message).await.is_err() {
                return;
            }
        }
    }
}

/// A 1080p stream over a connection that takes a third of it: the picture gets fewer bits and
/// stays close to the present, instead of falling behind further and further.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes half a minute"]
async fn a_slow_connection_gets_a_lighter_stream() {
    use pairly_plugins::screen::{Feedback, ScreenAudio, ScreenFrame};
    use std::time::Instant;

    const LINK: f64 = 1300.0;
    const SECONDS: u32 = 30;
    const FPS: u32 = 30;

    struct Shared(mpsc::UnboundedSender<Quality>);
    impl ScreenHost for Shared {
        fn start_sharing(&self, _: &PeerInfo, quality: Quality) -> Result<(), String> {
            self.0.send(quality).map_err(|e| e.to_string())
        }
    }
    /// When each picture came, how old it was, and its size.
    struct Watching(Instant, Mutex<Vec<(f64, f64, usize)>>);
    impl ScreenHost for Watching {
        fn resolution(&self, _internet: bool) -> Option<u16> {
            Some(1080)
        }
        fn frame(&self, _: &PeerInfo, frame: ScreenFrame) {
            let sent = f64::from_be_bytes(frame.data[..8].try_into().unwrap());
            let now = self.0.elapsed().as_secs_f64();
            let seen = (now, now - sent, frame.data.len());
            self.1.lock().unwrap().push(seen);
        }
    }

    init_logging();
    let relay = slow_worker::start(LINK).await;
    let net = MemoryNetwork::new();
    let (tx, mut asked) = mpsc::unbounded_channel();
    let begun = Instant::now();
    let seen = Arc::new(Watching(begun, Mutex::default()));
    let shared = ScreenPlugin::new(Arc::new(Shared(tx)));
    let watching = ScreenPlugin::new(seen.clone());
    let mut pc = start_with(&net, "pc", Some(relay), false, shared.clone()).await;
    let mut phone = start_with(&net, "phone", None, true, watching.clone()).await;
    pair(&mut pc, &mut phone).await;
    let (pc_id, phone_id) = (pc.node.device_id(), phone.node.device_id());
    net.set_reachable("phone", false).await;
    pc.wait_link(phone_id, TransportKind::Relay).await;
    phone.wait_link(pc_id, TransportKind::Relay).await;
    watching.request(pc_id, ScreenAction::Start).unwrap();
    let quality = asked.recv().await.unwrap();
    assert_eq!(quality.short_side, 1080);
    let screen = ScreenStarted {
        width: 1920,
        height: 1080,
        live: false,
        resizable: true,
    };
    shared.started(phone_id, screen).unwrap();

    // An encoder that does as it's told, and sound.
    let start = begun.elapsed().as_secs_f64();
    let sound = ScreenAudio {
        rate: 48_000,
        channels: 2,
        data: vec![1; 48_000 / FPS as usize * 4],
    };
    let (mut kbit, mut key, mut since_key) = (quality.kbit, true, 0);
    let mut rates = vec![(0.0, kbit)];
    let mut tick = tokio::time::interval(Duration::from_secs(1) / FPS);
    for _ in 0..SECONDS * FPS {
        tick.tick().await;
        since_key += 1;
        key |= since_key == 60;
        // Two seconds' bits: a key frame has those of 8 others.
        let share = (kbit * 250 / 67) as usize;
        let mut data = vec![7; if key { 8 * share } else { share }];
        let now = begun.elapsed().as_secs_f64();
        data[..8].copy_from_slice(&now.to_be_bytes());
        if key {
            since_key = 0;
        }
        let picture = ScreenFrame {
            data,
            key,
            config: false,
        };
        let Feedback {
            key_frame,
            kbit: rate,
        } = shared.frame(phone_id, &picture).unwrap();
        key = key_frame;
        if let Some(rate) = rate {
            kbit = rate;
            rates.push((now - start, rate));
        }
        shared.audio(phone_id, &sound).unwrap();
    }
    let seen = seen.1.lock().unwrap().clone();
    println!("the encoder was told: {rates:.1?}");
    for second in 0..SECONDS {
        let of = |(came, ..): &&(f64, f64, usize)| (came - start) as u32 == second;
        let came: Vec<_> = seen.iter().filter(of).collect();
        let age = came.iter().map(|p| p.1).fold(0.0, f64::max);
        let kbit = came.iter().map(|p| p.2).sum::<usize>() / 125;
        println!(
            "second {second}: {} pictures, {age:.2} s old at most, {kbit} kbit",
            came.len()
        );
    }
    let last: Vec<_> = seen
        .iter()
        .filter(|(came, ..)| came - start > f64::from(SECONDS) - 10.0)
        .collect();
    let received = last.iter().map(|p| p.2).sum::<usize>() as f64 / 1250.0;
    assert!(last.len() > 250, "only {} pictures at the end", last.len());
    assert!(last.iter().all(|(_, age, _)| *age < 1.5), "too late");
    assert!(received > LINK * 0.4, "only {received} kbit/s");
    pc.node.shutdown().await;
    phone.node.shutdown().await;
}

/// Raw protocol: a stream for a room nobody is in, with and without the right token.
async fn raw_join(relay: &Relay, join: &Join) -> u8 {
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
    endpoint.set_default_client_config(tls::client_config(relay.pin()).unwrap());
    let conn = endpoint
        .connect(relay.local_addr().unwrap(), proto::SERVER_NAME)
        .unwrap()
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&join.encode()).await.unwrap();
    let mut reply = [0u8; 1];
    recv.read_exact(&mut reply).await.unwrap();
    reply[0]
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_pins_and_empty_rooms() {
    let (relay, _) = start_relay().await;
    let mut join = Join {
        role: Role::Dial,
        room: [9; proto::ROOM_LEN],
        token: Some("wrong".into()),
    };
    assert_eq!(raw_join(&relay, &join).await, proto::DENIED);
    join.token = Some(TOKEN.into());
    assert_eq!(raw_join(&relay, &join).await, proto::NO_PEER);
    join.role = Role::Listen;
    assert_eq!(raw_join(&relay, &join).await, proto::ABSENT);

    // A client with the wrong pin refuses the relay's certificate.
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
    endpoint.set_default_client_config(tls::client_config([0; 32]).unwrap());
    let result = endpoint
        .connect(relay.local_addr().unwrap(), proto::SERVER_NAME)
        .unwrap()
        .await;
    assert!(result.is_err(), "connected despite a wrong pin");
    relay.shutdown().await;
}
