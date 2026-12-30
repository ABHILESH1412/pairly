//! Screen mirroring between a "phone" (shares) and a "PC" (views and controls) over the
//! in-memory network.
#![allow(clippy::unwrap_used)] // test helpers

use std::path::Path;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pairly_core::memory::MemoryNetwork;
use pairly_core::{DeviceId, DeviceType, NodeConfig, NodeEvent, PairlyNode, PeerInfo, Registry};
use pairly_crypto::FileKeyStore;
use pairly_plugins::input::{ButtonAction, Modifiers, MouseButton, SpecialKey};
use pairly_plugins::screen::{
    Quality, ScreenAction, ScreenAudio, ScreenFrame, ScreenHost, ScreenInput, ScreenKey,
    ScreenPlugin, ScreenStarted, TouchAction,
};
use tokio::sync::mpsc;

#[derive(Debug, PartialEq)]
enum Call {
    StartSharing(Quality),
    StopSharing,
    Input(ScreenInput),
    Started(ScreenStarted),
    Frame(usize, bool),
    Audio(u32, u8, usize),
    Stopped(String),
    Disconnected,
}

struct Host {
    calls: Mutex<mpsc::UnboundedSender<Call>>,
    refuse: bool,
    /// What its user chose for watching (0: automatic).
    resolution: Arc<AtomicU16>,
}

impl Host {
    fn call(&self, c: Call) {
        let _ = self.calls.lock().unwrap().send(c);
    }
}

impl ScreenHost for Host {
    fn start_sharing(&self, _: &PeerInfo, quality: Quality) -> Result<(), String> {
        if self.refuse {
            return Err("the user said no".into());
        }
        self.call(Call::StartSharing(quality));
        Ok(())
    }
    fn usual_resolution(&self) -> u16 {
        720
    }
    fn resolution(&self, internet: bool) -> Option<u16> {
        assert!(!internet, "the test network is a local one");
        Some(self.resolution.load(Ordering::SeqCst)).filter(|r| *r != 0)
    }
    fn stop_sharing(&self, _: &PeerInfo) {
        self.call(Call::StopSharing);
    }
    fn input(&self, _: &PeerInfo, input: ScreenInput) {
        self.call(Call::Input(input));
    }
    fn started(&self, _: &PeerInfo, s: ScreenStarted) {
        self.call(Call::Started(s));
    }
    fn frame(&self, _: &PeerInfo, f: ScreenFrame) {
        self.call(Call::Frame(f.data.len(), f.key));
    }
    fn audio(&self, _: &PeerInfo, a: ScreenAudio) {
        self.call(Call::Audio(a.rate, a.channels, a.data.len()));
    }
    fn stopped(&self, _: &PeerInfo, reason: &str) {
        self.call(Call::Stopped(reason.to_owned()));
    }
    fn disconnected(&self, _: DeviceId) {
        self.call(Call::Disconnected);
    }
}

struct Side {
    node: PairlyNode,
    screen: Arc<ScreenPlugin>,
    calls: mpsc::UnboundedReceiver<Call>,
    resolution: Arc<AtomicU16>,
}

impl Side {
    async fn next(&mut self) -> Call {
        tokio::time::timeout(Duration::from_secs(5), self.calls.recv())
            .await
            .expect("call in time")
            .unwrap()
    }

    /// Wait until it's connected to `peer`, or not any more.
    async fn linked(&self, peer: DeviceId, linked: bool) {
        let linked_now = || {
            let devices = self.node.devices().unwrap();
            devices.iter().any(|d| d.id == peer && d.link.is_some())
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while linked_now() != linked {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("link in time");
    }
}

async fn start(net: &MemoryNetwork, addr: &str, refuse: bool) -> Side {
    start_stored(net, addr, refuse, None).await
}

/// With its identity and paired devices kept in `storage`, if any.
async fn start_stored(
    net: &MemoryNetwork,
    addr: &str,
    refuse: bool,
    storage: Option<&Path>,
) -> Side {
    let (tx, calls) = mpsc::unbounded_channel();
    let resolution = Arc::<AtomicU16>::default();
    let screen = ScreenPlugin::new(Arc::new(Host {
        calls: Mutex::new(tx),
        refuse,
        resolution: resolution.clone(),
    }));
    let mut builder = PairlyNode::builder(NodeConfig::new(addr, DeviceType::Phone))
        .transport(net.transport(addr))
        .plugin(screen.clone());
    if let Some(dir) = storage {
        builder = builder
            .keystore(Arc::new(FileKeyStore::new(dir.join("identity.key"))))
            .registry(Registry::open(&dir.join("registry.db")).unwrap());
    }
    let node = builder.start().await.unwrap();
    Side {
        node,
        screen,
        calls,
        resolution,
    }
}

async fn pair(a: &Side, b: &Side) {
    let (mut ae, mut be) = (a.node.subscribe(), b.node.subscribe());
    let (a_id, b_id) = (a.node.device_id(), b.node.device_id());
    while !a.node.devices().unwrap().iter().any(|d| d.id == b_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    a.node.request_pair(b_id).await.unwrap();
    for (rx, node, peer) in [(&mut ae, &a.node, b_id), (&mut be, &b.node, a_id)] {
        loop {
            if let NodeEvent::PairingRequested { .. } = rx.recv().await.unwrap() {
                node.confirm_pair(peer, true).unwrap();
                break;
            }
        }
    }
    for rx in [&mut ae, &mut be] {
        while !matches!(rx.recv().await.unwrap(), NodeEvent::Connected { .. }) {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn share_watch_control_and_stop() {
    let net = MemoryNetwork::new();
    let mut phone = start(&net, "phone", false).await;
    let mut pc = start(&net, "pc", false).await;
    pair(&phone, &pc).await;
    let (phone_id, pc_id) = (phone.node.device_id(), pc.node.device_id());

    pc.screen.request(phone_id, ScreenAction::Start).unwrap();
    // No resolution was chosen: the sharer's own.
    let usual = Quality::new(None, 720, false);
    assert_eq!(phone.next().await, Call::StartSharing(usual));

    let size = ScreenStarted {
        width: 720,
        height: 1600,
        live: true,
        resizable: true,
    };
    phone.screen.started(pc_id, size).unwrap();
    assert_eq!(pc.next().await, Call::Started(size));
    let frame = |len, key, config| ScreenFrame {
        data: vec![7; len],
        key,
        config,
    };
    phone.screen.frame(pc_id, &frame(40, true, true)).unwrap();
    phone
        .screen
        .frame(pc_id, &frame(200_000, true, false))
        .unwrap();
    phone
        .screen
        .frame(pc_id, &frame(3_000, false, false))
        .unwrap();
    assert_eq!(pc.next().await, Call::Frame(40, true));
    assert_eq!(pc.next().await, Call::Frame(200_000, true));
    assert_eq!(pc.next().await, Call::Frame(3_000, false));
    assert!(
        phone
            .screen
            .frame(pc_id, &frame(2_000_000, true, false))
            .is_err(),
        "frame size cap"
    );

    // Sound with the picture: 20 ms of 48 kHz stereo.
    let sound = |rate, channels, len| ScreenAudio {
        rate,
        channels,
        data: vec![1; len],
    };
    phone.screen.audio(pc_id, &sound(48_000, 2, 3_840)).unwrap();
    assert_eq!(pc.next().await, Call::Audio(48_000, 2, 3_840));
    // Half a sample, a silly rate, too much at once: refused.
    assert!(phone.screen.audio(pc_id, &sound(48_000, 2, 3_841)).is_err());
    assert!(phone.screen.audio(pc_id, &sound(1_000, 2, 4)).is_err());
    assert!(
        phone
            .screen
            .audio(pc_id, &sound(48_000, 2, 1 << 20))
            .is_err()
    );

    // Control from the PC: positions are clamped to the screen; nonsense is refused.
    pc.screen
        .input(phone_id, ScreenInput::Tap { x: 0.5, y: 1.5 })
        .unwrap();
    assert_eq!(
        phone.next().await,
        Call::Input(ScreenInput::Tap { x: 0.5, y: 1.0 })
    );
    let swipe = ScreenInput::Swipe {
        points: vec![(0.5, 0.8), (0.5, 0.2)],
        duration_ms: 300,
    };
    pc.screen.input(phone_id, swipe.clone()).unwrap();
    assert_eq!(phone.next().await, Call::Input(swipe));
    pc.screen
        .input(
            phone_id,
            ScreenInput::Key {
                key: ScreenKey::Back,
            },
        )
        .unwrap();
    assert_eq!(
        phone.next().await,
        Call::Input(ScreenInput::Key {
            key: ScreenKey::Back
        })
    );
    // A finger as it moves, the wheel, a shortcut: in order.
    let touch = |action, x| ScreenInput::Touch { action, x, y: 0.5 };
    let live = [
        touch(TouchAction::Down, 0.1),
        touch(TouchAction::Move, 0.2),
        touch(TouchAction::Move, 0.3),
        touch(TouchAction::Up, 0.3),
        ScreenInput::ScrollAt {
            x: 0.5,
            y: 0.5,
            dx: 0.0,
            dy: -1.5,
        },
        ScreenInput::Combo {
            key: None,
            text: Some("a".into()),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        },
    ];
    for input in &live {
        pc.screen.input(phone_id, input.clone()).unwrap();
    }
    for input in live {
        assert_eq!(phone.next().await, Call::Input(input));
    }
    pc.screen
        .input(phone_id, touch(TouchAction::Move, 7.0))
        .unwrap();
    assert_eq!(
        phone.next().await,
        Call::Input(touch(TouchAction::Move, 1.0))
    );
    assert!(
        pc.screen
            .input(phone_id, touch(TouchAction::Down, f32::NAN))
            .is_err()
    );
    let one_point = ScreenInput::Swipe {
        points: vec![(0.1, 0.1)],
        duration_ms: 100,
    };
    assert!(pc.screen.input(phone_id, one_point).is_err());

    pc.screen.request(phone_id, ScreenAction::Stop).unwrap();
    assert_eq!(phone.next().await, Call::StopSharing);
    phone.screen.stopped(pc_id, "stopped on the phone").unwrap();
    assert_eq!(
        pc.next().await,
        Call::Stopped("stopped on the phone".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pc_controls_another_pcs_screen() {
    let net = MemoryNetwork::new();
    let mut shared = start(&net, "shared", false).await;
    let viewer = start(&net, "viewer", false).await;
    pair(&shared, &viewer).await;
    let id = shared.node.device_id();

    // The mouse: moves (clamped), buttons where they happen, the wheel.
    let sent = [
        ScreenInput::Pointer { x: 0.25, y: 0.75 },
        ScreenInput::Button {
            x: 0.3,
            y: 0.4,
            button: MouseButton::Right,
            action: ButtonAction::Press,
        },
        ScreenInput::Button {
            x: 0.3,
            y: 0.4,
            button: MouseButton::Right,
            action: ButtonAction::Release,
        },
        ScreenInput::Wheel { dx: 0.0, dy: 3.0 },
    ];
    for input in &sent {
        viewer.screen.input(id, input.clone()).unwrap();
        assert_eq!(shared.next().await, Call::Input(input.clone()));
    }
    viewer
        .screen
        .input(id, ScreenInput::Pointer { x: -1.0, y: 2.0 })
        .unwrap();
    assert_eq!(
        shared.next().await,
        Call::Input(ScreenInput::Pointer { x: 0.0, y: 1.0 })
    );
    viewer
        .screen
        .input(id, ScreenInput::Wheel { dx: 0.0, dy: 500.0 })
        .unwrap();
    assert_eq!(
        shared.next().await,
        Call::Input(ScreenInput::Wheel { dx: 0.0, dy: 20.0 })
    );
    assert!(
        viewer
            .screen
            .input(
                id,
                ScreenInput::Pointer {
                    x: f32::NAN,
                    y: 0.5
                }
            )
            .is_err()
    );

    // The keyboard: shortcuts, special keys, the Windows key alone.
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    let combos = [
        ScreenInput::Combo {
            key: None,
            text: Some("c".into()),
            modifiers: ctrl,
        },
        ScreenInput::Combo {
            key: Some(SpecialKey::F(5)),
            text: None,
            modifiers: Modifiers::default(),
        },
        ScreenInput::Combo {
            key: None,
            text: None,
            modifiers: Modifiers {
                logo: true,
                ..Modifiers::default()
            },
        },
    ];
    for input in &combos {
        viewer.screen.input(id, input.clone()).unwrap();
        assert_eq!(shared.next().await, Call::Input(input.clone()));
    }
    assert!(
        viewer
            .screen
            .input(
                id,
                ScreenInput::Combo {
                    key: None,
                    text: Some("x".repeat(5000)),
                    modifiers: ctrl,
                }
            )
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_resolution_changes_while_watching() {
    let net = MemoryNetwork::new();
    let mut shared = start(&net, "shared", false).await;
    let mut viewer = start(&net, "viewer", false).await;
    pair(&shared, &viewer).await;
    let (id, viewer_id) = (shared.node.device_id(), viewer.node.device_id());
    let choose = |side: &Side, resolution| {
        side.resolution.store(resolution, Ordering::SeqCst);
        side.screen.resolution_changed();
    };
    let wanted = |resolution| Call::StartSharing(Quality::new(Some(resolution), 720, false));

    // Chosen before watching anything: asked for from the start.
    choose(&viewer, 480);
    viewer.screen.request(id, ScreenAction::Start).unwrap();
    assert_eq!(shared.next().await, wanted(480));
    let mut size = ScreenStarted {
        width: 848,
        height: 480,
        live: false,
        resizable: true,
    };
    shared.screen.started(viewer_id, size).unwrap();
    assert_eq!(viewer.next().await, Call::Started(size));

    // Another one while watching: the stream changes, and goes on from a key frame.
    let frame = |len, key| ScreenFrame {
        data: vec![7; len],
        key,
        config: false,
    };
    shared.screen.frame(viewer_id, &frame(9, true)).unwrap();
    assert_eq!(viewer.next().await, Call::Frame(9, true));
    choose(&viewer, 1080);
    assert_eq!(shared.next().await, wanted(1080));
    (size.width, size.height) = (1920, 1080);
    shared.screen.started(viewer_id, size).unwrap();
    let feedback = shared.screen.frame(viewer_id, &frame(5, false)).unwrap();
    assert!(
        feedback.key_frame,
        "a picture that builds on the old stream isn't sent"
    );
    shared.screen.frame(viewer_id, &frame(20, true)).unwrap();
    assert_eq!(viewer.next().await, Call::Started(size));
    assert_eq!(viewer.next().await, Call::Frame(20, true));

    // The same again: nothing to ask. One picked before the last stream began: asked then.
    choose(&viewer, 1080);
    viewer.resolution.store(360, Ordering::SeqCst);
    shared.screen.started(viewer_id, size).unwrap();
    assert_eq!(viewer.next().await, Call::Started(size));
    assert_eq!(shared.next().await, wanted(360));

    // An older Pairly isn't asked again: its user might be, each time.
    size.resizable = false;
    shared.screen.started(viewer_id, size).unwrap();
    assert_eq!(viewer.next().await, Call::Started(size));
    choose(&viewer, 720);
    viewer.screen.request(id, ScreenAction::Stop).unwrap();
    assert_eq!(shared.next().await, Call::StopSharing);

    // Not watching any more: it's only remembered.
    choose(&viewer, 480);
    viewer.screen.request(id, ScreenAction::Start).unwrap();
    assert_eq!(shared.next().await, wanted(480));
}

/// A screen being shared by `shared` with `viewer`, both of whom know it.
async fn sharing(net: &MemoryNetwork, viewers: Option<&Path>) -> (Side, Side) {
    let mut shared = start(net, "shared", false).await;
    let mut viewer = start_stored(net, "viewer", false, viewers).await;
    pair(&shared, &viewer).await;
    let (id, viewer_id) = (shared.node.device_id(), viewer.node.device_id());
    viewer.screen.request(id, ScreenAction::Start).unwrap();
    assert!(matches!(shared.next().await, Call::StartSharing(_)));
    let size = ScreenStarted {
        width: 1280,
        height: 720,
        live: false,
        resizable: true,
    };
    shared.screen.started(viewer_id, size).unwrap();
    assert_eq!(viewer.next().await, Call::Started(size));
    let first = ScreenFrame {
        data: vec![7; 10],
        key: true,
        config: false,
    };
    shared.screen.frame(viewer_id, &first).unwrap();
    assert_eq!(viewer.next().await, Call::Frame(10, true));
    (shared, viewer)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_gap_in_the_link_doesnt_end_the_stream() {
    let net = MemoryNetwork::new();
    let (mut shared, mut viewer) = sharing(&net, None).await;
    let (id, viewer_id) = (shared.node.device_id(), viewer.node.device_id());
    let frame = |len, key| ScreenFrame {
        data: vec![7; len],
        key,
        config: false,
    };
    net.set_reachable("viewer", false).await;
    shared.linked(viewer_id, false).await;
    viewer.linked(id, false).await;
    assert!(shared.screen.frame(viewer_id, &frame(20, false)).is_err());
    net.set_reachable("viewer", true).await;
    // The recorder went on, and makes a key frame when asked: the stream resumes from there.
    let resumed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let feedback = shared.screen.frame(viewer_id, &frame(30, false));
            if feedback.is_ok_and(|f| f.key_frame) {
                let _ = shared.screen.frame(viewer_id, &frame(40, true));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            if let Ok(call) = viewer.calls.try_recv() {
                break call;
            }
        }
    });
    assert_eq!(
        resumed.await.expect("resumed in time"),
        Call::Frame(40, true)
    );

    // What's said during a gap arrives after it: the viewer's window was closed.
    net.set_reachable("viewer", false).await;
    viewer.linked(id, false).await;
    viewer.screen.request(id, ScreenAction::Stop).unwrap();
    net.set_reachable("viewer", true).await;
    assert_eq!(shared.next().await, Call::StopSharing);
}

/// Unpaired in the middle of it: the sharing ends at once. The viewer, who isn't told, gives
/// up when the gap gets too long.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_ends_with_its_device() {
    let net = MemoryNetwork::new();
    let (mut shared, mut viewer) = sharing(&net, None).await;
    let (id, viewer_id) = (shared.node.device_id(), viewer.node.device_id());
    let unpaired = std::time::Instant::now();
    shared.node.unpair(viewer_id).unwrap();
    assert_eq!(shared.next().await, Call::Disconnected);
    assert!(unpaired.elapsed() < Duration::from_secs(2));
    viewer.linked(id, false).await;
    assert!(
        viewer.calls.try_recv().is_err(),
        "it may be back any moment"
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(viewer.next().await, Call::Disconnected);
}

/// A device that comes back restarted isn't sharing (or watching) any more.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_ends_the_stream() {
    let net = MemoryNetwork::new();
    let dir = tempfile::tempdir().unwrap();
    let (mut shared, viewer) = sharing(&net, Some(dir.path())).await;
    let viewer_id = viewer.node.device_id();
    let left = std::time::Instant::now();
    viewer.node.shutdown().await;
    drop(viewer);
    let again = start_stored(&net, "viewer", false, Some(dir.path())).await;
    assert_eq!(again.node.device_id(), viewer_id);
    assert_eq!(shared.next().await, Call::Disconnected);
    assert!(left.elapsed() < Duration::from_secs(5), "not just the gap");
}

/// Paused and resumed right away: the stream ends on the other side too, for which the link was
/// only gone for a moment. Watching again works.
#[tokio::test(flavor = "multi_thread")]
async fn a_short_pause_ends_the_stream_on_both_sides() {
    for by_viewer in [true, false] {
        let net = MemoryNetwork::new();
        let (mut shared, mut viewer) = sharing(&net, None).await;
        let (id, viewer_id) = (shared.node.device_id(), viewer.node.device_id());
        let (node, other) = if by_viewer {
            (&viewer.node, id)
        } else {
            (&shared.node, viewer_id)
        };
        let paused = std::time::Instant::now();
        node.set_paused(other, true).await.unwrap();
        node.set_paused(other, false).await.unwrap();
        assert_eq!(shared.next().await, Call::Disconnected);
        assert_eq!(viewer.next().await, Call::Disconnected);
        assert!(
            paused.elapsed() < Duration::from_secs(5),
            "not just the gap"
        );

        viewer.linked(id, true).await;
        viewer.screen.request(id, ScreenAction::Start).unwrap();
        while !matches!(shared.next().await, Call::StartSharing(_)) {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_reported() {
    let net = MemoryNetwork::new();
    let phone = start(&net, "phone", true).await;
    let mut pc = start(&net, "pc", false).await;
    pair(&phone, &pc).await;
    pc.screen
        .request(phone.node.device_id(), ScreenAction::Start)
        .unwrap();
    assert_eq!(pc.next().await, Call::Stopped("the user said no".into()));
}
