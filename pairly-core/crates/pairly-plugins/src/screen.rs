//! Screen mirroring: one device shows its screen to another as an H.264 stream, and the viewer
//! controls it: taps, swipes, keys and text for a phone's screen; the pointer, mouse buttons,
//! wheel and key combinations for a PC's (a PC watching another PC).
//!
//! Over the local network or the internet relay, not Bluetooth (far too slow for video). A
//! stream keeps going when its session moves between the LAN and the relay, with a gap of a few
//! seconds at most, and stops if it moves to Bluetooth.
//!
//! Flow: the viewer sends `screen.request {Start}`; the sharing device asks its user, then sends
//! `screen.started`, a stream of `screen.frame`s (unreliable: a late frame is useless), and
//! `screen.stopped` at the end. The viewer sends `screen.input` while watching and
//! `screen.request {Stop}` to end it.
//!
//! The viewer's user picks the resolution, or leaves it to the sharer (see [`Quality`]). Over
//! the relay the stream takes fewer bits than on the local network, and the sound goes mono at
//! half the rate. Another resolution while watching is another `screen.request {Start}`: the
//! sharer changes its stream and says `screen.started` again. On a link too slow for that, the
//! picture stays as big and gets fewer bits (see [`stream`]).

mod stream;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use async_trait::async_trait;
use pairly_core::{
    CoreError, DeviceId, Envelope, OutboundPacket, PacketBody, PeerInfo, Plugin, PluginCtx,
    Priority, Result, TransportKind,
};
use serde::{Deserialize, Serialize};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::debug;

use self::stream::{Pass, Rate, Stream};
use crate::input::{ButtonAction, Modifiers, MouseButton, SpecialKey};
use crate::peers::{Peers, lock};

/// The biggest single frame (a key frame of a detailed screen is a few hundred KB).
pub const MAX_FRAME: usize = 900 * 1024;
/// Points in one swipe.
pub const MAX_SWIPE_POINTS: usize = 256;
pub const MAX_TEXT: usize = 1000;
/// Frames waiting to go out before a camera skips ahead (about 200 ms of video): beyond this
/// the link is slower than the stream, and waiting would only make the picture lag.
pub const MAX_VIDEO_BACKLOG: usize = 6;
/// Sound packets (20 ms each) allowed to wait before newer ones are dropped.
pub const MAX_AUDIO_BACKLOG: usize = 10;
/// How long a stream outlives its link. Leaving home, a phone needs a few seconds to be back
/// over the internet.
const LINK_GAP: Duration = Duration::from_secs(6);

/// The resolutions a viewer offers: the picture's shorter side in pixels, sharpest first.
pub const RESOLUTIONS: [u16; 4] = [1080, 720, 480, 360];

/// What a sharer's video should be for its viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quality {
    /// The picture's longer side at most, in pixels. For a PC's screen; a phone's, taller than
    /// 16:9, only keeps to the shorter side.
    pub long_side: u32,
    /// Its shorter side at most: the "1080" of 1080p.
    pub short_side: u32,
    /// Frames per second.
    pub fps: u32,
    /// Kilobits per second.
    pub kbit: u32,
}

impl Quality {
    /// For a viewer that wants `resolution`, on the internet relay or a local network. `None`
    /// leaves it to the sharer: `usual` on a local network, and over the internet a light 720p
    /// that fits most mobile connections.
    pub fn new(resolution: Option<u16>, usual: u16, internet: bool) -> Self {
        let quality = |long_side, short_side, fps, kbit| Self {
            long_side,
            short_side,
            fps,
            kbit,
        };
        match (resolution.unwrap_or(usual), internet) {
            (_, true) if resolution.is_none() => quality(1280, 720, 20, 1500),
            (1080.., true) => quality(1920, 1080, 30, 4000),
            (720.., true) => quality(1280, 720, 30, 2500),
            (480.., true) => quality(854, 480, 20, 1000),
            (_, true) => quality(640, 360, 20, 600),
            (1080.., false) => quality(1920, 1080, 30, 6000),
            (720.., false) => quality(1280, 720, 30, 6000),
            (480.., false) => quality(854, 480, 30, 3000),
            (_, false) => quality(640, 360, 30, 1500),
        }
    }

    /// The video's size for a `width`×`height` screen: shrunk to fit (never enlarged), keeping
    /// its shape, whichever way it's turned. Both sides a multiple of 8, as H.264 prefers.
    ///
    /// Both sides are held to: every phone's decoder takes 1920×1080, but a picture past it (a
    /// 1920×1200 laptop's) needs a decoder level many lack, and they then show nothing.
    pub fn fit(&self, width: u32, height: u32) -> (u32, u32) {
        let (width, height) = (width.max(8), height.max(8));
        let (max_w, max_h) = if width >= height {
            (self.long_side, self.short_side)
        } else {
            (self.short_side, self.long_side)
        };
        let (max_w, max_h) = (max_w.min(width), max_h.min(height));
        let scaled = |side: u32, num: u32, den: u32| {
            (u64::from(side) * u64::from(num) / u64::from(den)) as u32
        };
        // The smaller of the two ratios.
        let (w, h) = if u64::from(width) * u64::from(max_h) > u64::from(height) * u64::from(max_w) {
            (max_w, scaled(height, max_w, width))
        } else {
            (scaled(width, max_h, height), max_h)
        };
        ((w & !7).max(8), (h & !7).max(8))
    }

    /// The same, within what any sharer can do: for numbers from another process.
    pub fn checked(self) -> Self {
        Self {
            long_side: self.long_side.clamp(64, 4096),
            short_side: self.short_side.clamp(64, 4096),
            fps: self.fps.clamp(1, 60),
            kbit: self.kbit.clamp(100, 50_000),
        }
    }
}

/// What the viewer's link asks of the encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Feedback {
    /// Make a key frame now: pictures were lost, and more are skipped until the next one (a
    /// picture can't be decoded without the ones before it).
    pub key_frame: bool,
    /// Take this many kilobits per second from now on: the link can't keep up with more, or can
    /// again.
    pub kbit: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenAction {
    Start,
    Stop,
}

/// Viewer → sharer: start or stop sharing your screen with me.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRequest {
    pub action: ScreenAction,
    /// To start with: the picture's shorter side in pixels (one of [`RESOLUTIONS`]). `None`
    /// leaves it to the sharer, and so does one with an older Pairly, whatever is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<u16>,
}

impl PacketBody for ScreenRequest {
    const TYPE: &'static str = "screen.request";
}

/// Sharer → viewer: the stream begins (video size in pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenStarted {
    pub width: u32,
    pub height: u32,
    /// This touch screen takes [`ScreenInput::Touch`], [`ScreenInput::ScrollAt`] and
    /// [`ScreenInput::Combo`] as they happen. Without it (an older Pairly, or a phone that can
    /// only replay whole gestures) the viewer sends finished taps and swipes.
    #[serde(default)]
    pub live: bool,
    /// Follows [`ScreenRequest::resolution`], also while it's sharing. Without it (an older
    /// Pairly) asking again may bother its user again.
    #[serde(default)]
    pub resizable: bool,
}

impl PacketBody for ScreenStarted {
    const TYPE: &'static str = "screen.started";
}

/// Sharer → viewer: the stream ended (or never started), and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenStopped {
    pub reason: String,
}

impl PacketBody for ScreenStopped {
    const TYPE: &'static str = "screen.stopped";
}

/// Sharer → viewer: one H.264 access unit (Annex B byte stream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenFrame {
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
    /// Decoding can start here.
    pub key: bool,
    /// Codec setup (SPS/PPS) rather than a picture.
    #[serde(default)]
    pub config: bool,
}

impl PacketBody for ScreenFrame {
    const TYPE: &'static str = "screen.frame";
}

/// Sharer → viewer: a moment of the shared device's sound, as 16-bit signed little-endian
/// samples, channels interleaved. Uncompressed: on the local network its 1.5 Mbit/s (48 kHz
/// stereo) is less than the video's; over the relay it's sent mono at half the rate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenAudio {
    pub rate: u32,
    pub channels: u8,
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
}

impl PacketBody for ScreenAudio {
    const TYPE: &'static str = "screen.audio";
}

/// The most audio in one packet (about a third of a second at 48 kHz stereo).
pub const MAX_AUDIO: usize = 64 * 1024;

impl ScreenAudio {
    fn usable(&self) -> bool {
        (8_000..=96_000).contains(&self.rate)
            && (1..=2).contains(&self.channels)
            && !self.data.is_empty()
            && self.data.len() <= MAX_AUDIO
            && self
                .data
                .len()
                .is_multiple_of(2 * usize::from(self.channels))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenKey {
    Back,
    Home,
    Recents,
    Enter,
    Backspace,
    /// Removes the character after the cursor.
    Delete,
    /// The arrows move the cursor in the focused text field.
    Left,
    Right,
    Up,
    Down,
}

/// What a finger on a touch screen just did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchAction {
    Down,
    Move,
    Up,
    /// The touch ended without counting as one (the viewer lost the mouse mid-drag).
    Cancel,
}

/// Which way a touchpad swipe's fingers moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwipeDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Viewer → sharer: control the shared screen. Positions are fractions (0–1) of the video.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ScreenInput {
    Tap {
        x: f32,
        y: f32,
    },
    LongPress {
        x: f32,
        y: f32,
    },
    /// A drag through `points`, taking `duration_ms`.
    Swipe {
        points: Vec<(f32, f32)>,
        duration_ms: u32,
    },
    Key {
        key: ScreenKey,
    },
    Text {
        text: String,
    },
    /// Scroll by a fraction of the screen (two fingers on a touch screen).
    Scroll {
        dx: f32,
        dy: f32,
    },
    /// A PC's screen: the pointer moved here (sent unreliably: the next move overtakes a lost
    /// one).
    Pointer {
        x: f32,
        y: f32,
    },
    /// A PC's screen: a mouse button pressed, released or clicked here.
    Button {
        x: f32,
        y: f32,
        button: MouseButton,
        action: ButtonAction,
    },
    /// A PC's screen: mouse wheel steps (positive: down, right).
    Wheel {
        dx: f32,
        dy: f32,
    },
    /// A live phone screen: one finger, as it moves. Moves are sent unreliably.
    Touch {
        action: TouchAction,
        x: f32,
        y: f32,
    },
    /// A live phone screen: mouse wheel steps (positive: down, right) with the pointer here.
    ScrollAt {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    /// A PC's screen or a live phone's: a key or text with modifiers held (shortcuts, function
    /// keys). With neither, the modifiers alone are tapped (the Windows key opens the Start
    /// menu).
    Combo {
        key: Option<SpecialKey>,
        text: Option<String>,
        #[serde(default)]
        modifiers: Modifiers,
    },
    /// A PC's screen: a touchpad swipe with several fingers (in Control mode, where the
    /// viewer's own desktop leaves its gestures alone). The sharer does what its desktop does
    /// for that swipe: switch workspace or virtual desktop, show them all…
    Gesture {
        fingers: u8,
        direction: SwipeDirection,
    },
}

impl PacketBody for ScreenInput {
    const TYPE: &'static str = "screen.input";
}

impl ScreenInput {
    /// Positions inside the screen, a sane swipe, bounded text; `None` if it can't be fixed.
    fn sanitized(self) -> Option<Self> {
        let unit = |v: f32| v.is_finite().then(|| v.clamp(0.0, 1.0));
        Some(match self {
            Self::Tap { x, y } => Self::Tap {
                x: unit(x)?,
                y: unit(y)?,
            },
            Self::LongPress { x, y } => Self::LongPress {
                x: unit(x)?,
                y: unit(y)?,
            },
            Self::Swipe {
                points,
                duration_ms,
            } => {
                let points: Vec<(f32, f32)> = points
                    .into_iter()
                    .take(MAX_SWIPE_POINTS)
                    .map(|(x, y)| Some((unit(x)?, unit(y)?)))
                    .collect::<Option<_>>()?;
                if points.len() < 2 {
                    return None;
                }
                Self::Swipe {
                    points,
                    duration_ms: duration_ms.clamp(10, 10_000),
                }
            }
            Self::Key { key } => Self::Key { key },
            Self::Scroll { dx, dy } => {
                let step = |v: f32| v.is_finite().then(|| v.clamp(-2.0, 2.0));
                Self::Scroll {
                    dx: step(dx)?,
                    dy: step(dy)?,
                }
            }
            Self::Text { text } if text.len() <= MAX_TEXT => Self::Text { text },
            Self::Text { .. } => return None,
            Self::Pointer { x, y } => Self::Pointer {
                x: unit(x)?,
                y: unit(y)?,
            },
            Self::Button {
                x,
                y,
                button,
                action,
            } => Self::Button {
                x: unit(x)?,
                y: unit(y)?,
                button,
                action,
            },
            Self::Wheel { dx, dy } => {
                let steps = |v: f32| v.is_finite().then(|| v.clamp(-20.0, 20.0));
                Self::Wheel {
                    dx: steps(dx)?,
                    dy: steps(dy)?,
                }
            }
            Self::Touch { action, x, y } => Self::Touch {
                action,
                x: unit(x)?,
                y: unit(y)?,
            },
            Self::ScrollAt { x, y, dx, dy } => {
                let steps = |v: f32| v.is_finite().then(|| v.clamp(-20.0, 20.0));
                Self::ScrollAt {
                    x: unit(x)?,
                    y: unit(y)?,
                    dx: steps(dx)?,
                    dy: steps(dy)?,
                }
            }
            Self::Gesture { fingers, direction } if (3..=5).contains(&fingers) => {
                Self::Gesture { fingers, direction }
            }
            Self::Gesture { .. } => return None,
            Self::Combo { text: Some(t), .. } if t.len() > MAX_TEXT => return None,
            Self::Combo {
                key,
                text,
                modifiers,
            } => Self::Combo {
                key: key.filter(|k| !matches!(k, SpecialKey::F(n) if !(1..=24).contains(n))),
                text: text.filter(|t| !t.is_empty()),
                modifiers,
            },
        })
    }

    /// Only worth sending while fresh (the pointer or a finger moving, scrolling).
    fn is_motion(&self) -> bool {
        matches!(
            self,
            Self::Pointer { .. }
                | Self::ScrollAt { .. }
                | Self::Touch {
                    action: TouchAction::Move,
                    ..
                }
        )
    }
}

/// Each side implements its half.
pub trait ScreenHost: Send + Sync + 'static {
    // The sharer:

    /// A viewer asks to see this screen: ask the user, then call [`ScreenPlugin::started`] and
    /// send video of this `quality`, and as each [`Feedback`] says. Asked again by a viewer it's
    /// sharing with: change to the new quality, call `started` again and go on from a key frame.
    fn start_sharing(
        &self,
        _from: &PeerInfo,
        _quality: Quality,
    ) -> std::result::Result<(), String> {
        Err("this device can't share its screen".into())
    }
    fn stop_sharing(&self, _from: &PeerInfo) {}
    fn input(&self, _from: &PeerInfo, _input: ScreenInput) {}
    /// The resolution this screen is shared at on a local network when its viewer leaves that
    /// to it (one of [`RESOLUTIONS`]).
    fn usual_resolution(&self) -> u16 {
        1080
    }

    // The viewer:

    /// The resolution the user chose for watching other screens over the internet, or on a
    /// local network (`None`: automatic). After it changes, call
    /// [`ScreenPlugin::resolution_changed`].
    fn resolution(&self, _internet: bool) -> Option<u16> {
        None
    }
    fn started(&self, _from: &PeerInfo, _screen: ScreenStarted) {}
    fn frame(&self, _from: &PeerInfo, _frame: ScreenFrame) {}
    /// Sound to play along with the picture.
    fn audio(&self, _from: &PeerInfo, _audio: ScreenAudio) {}
    fn stopped(&self, _from: &PeerInfo, _reason: &str) {}
    /// The device went away (not just for a moment): end any stream with it (either side).
    fn disconnected(&self, _peer: DeviceId) {}
}

pub struct ScreenPlugin {
    me: Weak<Self>,
    host: Arc<dyn ScreenHost>,
    /// Devices whose link was lost stay for the length of a [`LINK_GAP`]: what's said to them
    /// meanwhile arrives when they're back.
    peers: Peers,
    /// The end of the gap for each of those.
    gaps: Mutex<HashMap<DeviceId, AbortHandle>>,
    /// This device's screen, on its way to each of its viewers.
    streams: Mutex<HashMap<DeviceId, Stream>>,
    /// The kilobits per second each of them asked for last.
    asked: Mutex<HashMap<DeviceId, u32>>,
    /// The screens being watched here.
    watching: Mutex<HashMap<DeviceId, Watched>>,
}

/// A screen this device asked to see.
#[derive(Clone, Copy)]
struct Watched {
    /// What was asked for, and whether over the internet.
    resolution: Option<u16>,
    internet: bool,
    /// It can change while it's shown (see [`ScreenStarted::resizable`]).
    resizable: bool,
}

/// Links fast enough for video: the local network (or the in-process test network) and the
/// internet relay. Not Bluetooth.
fn can_stream(kind: Option<TransportKind>) -> bool {
    matches!(
        kind,
        Some(TransportKind::Lan | TransportKind::Memory | TransportKind::Relay)
    )
}

const NOT_ON_BLUETOOTH: &str = "screen sharing doesn't work over Bluetooth (too slow): use the \
     same Wi-Fi or the internet relay";

/// The sound for a slower link: mono, and at a `step`th of the rate when it's 32 kHz or more
/// (each output sample averages the frames it replaces). With 2, a quarter of the data for
/// 48 kHz stereo.
fn lighter(audio: &ScreenAudio, step: usize) -> ScreenAudio {
    let channels = usize::from(audio.channels.max(1));
    let step = if audio.rate >= 32_000 { step } else { 1 };
    let samples: Vec<i32> = audio
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i32::from(i16::from_le_bytes(*b)))
        .collect();
    let mut data = Vec::with_capacity(samples.len() / (channels * step) * 2);
    for group in samples.chunks_exact(channels * step) {
        let mean = group.iter().sum::<i32>() / group.len() as i32;
        data.extend_from_slice(&(mean as i16).to_le_bytes());
    }
    ScreenAudio {
        rate: audio.rate / step as u32,
        channels: 1,
        data,
    }
}

impl ScreenPlugin {
    pub fn new(host: Arc<dyn ScreenHost>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            host,
            peers: Peers::default(),
            gaps: Mutex::default(),
            streams: Mutex::default(),
            asked: Mutex::default(),
            watching: Mutex::default(),
        })
    }

    fn watching(&self) -> MutexGuard<'_, HashMap<DeviceId, Watched>> {
        lock(&self.watching)
    }

    /// Whether `peer`'s screen can be asked for over the link it's on now, or why not.
    pub fn require_link(&self, peer: DeviceId) -> Result<()> {
        if can_stream(self.peers.transport(peer)) {
            Ok(())
        } else {
            Err(CoreError::Transport(NOT_ON_BLUETOOTH.into()))
        }
    }

    /// Whether `peer` is reached through the internet relay.
    pub fn over_internet(&self, peer: DeviceId) -> bool {
        self.peers.transport(peer) == Some(TransportKind::Relay)
    }

    /// Viewer: ask `peer` to share its screen, at the resolution the user chose (see
    /// [`ScreenHost::resolution`]), or to stop.
    pub fn request(&self, peer: DeviceId, action: ScreenAction) -> Result<()> {
        let mut resolution = None;
        if action == ScreenAction::Start {
            self.require_link(peer)?;
            let internet = self.over_internet(peer);
            resolution = self.host.resolution(internet);
            let mut watching = self.watching();
            let resizable = watching.get(&peer).is_some_and(|w| w.resizable);
            let watched = Watched {
                resolution,
                internet,
                resizable,
            };
            watching.insert(peer, watched);
        } else {
            self.watching().remove(&peer);
        }
        let request = ScreenRequest { action, resolution };
        self.peers
            .send(peer, OutboundPacket::reliable(&request, Priority::Control)?)
    }

    /// Viewer: the user chose another resolution. The screens being watched change to it.
    pub fn resolution_changed(&self) {
        let watched: Vec<DeviceId> = self.watching().keys().copied().collect();
        for peer in watched {
            self.keep_resolution(peer);
        }
    }

    /// Ask again for a screen being watched if it was asked for at another resolution than the
    /// one that goes with its link now. Not from an older Pairly: see
    /// [`ScreenStarted::resizable`].
    fn keep_resolution(&self, peer: DeviceId) {
        let Some(watched) = self.watching().get(&peer).copied() else {
            return;
        };
        let internet = self.over_internet(peer);
        let asked = (watched.internet, watched.resolution);
        if watched.resizable
            && asked != (internet, self.host.resolution(internet))
            && let Err(e) = self.request(peer, ScreenAction::Start)
        {
            debug!(%peer, error = %e, "can't change the screen's resolution");
        }
    }

    /// Viewer: control the shared screen.
    pub fn input(&self, peer: DeviceId, input: ScreenInput) -> Result<()> {
        let input = input
            .sanitized()
            .ok_or(CoreError::Violation("bad screen input"))?;
        let packet = if input.is_motion() {
            OutboundPacket::unreliable(&input, Priority::Interactive)?
        } else {
            OutboundPacket::reliable(&input, Priority::Interactive)?
        };
        self.peers.send(peer, packet)
    }

    /// Sharer: the stream starts, or goes on at another size. Nothing of the one before it
    /// follows: the next picture sent is a key frame.
    pub fn started(&self, peer: DeviceId, screen: ScreenStarted) -> Result<()> {
        self.require_link(peer)?;
        self.peers.drop_unreliable(peer, Priority::Video);
        {
            let mut streams = lock(&self.streams);
            let rate = self.rate(peer, streams.get(&peer));
            let stream = Stream::new(self.link(peer), self.over_internet(peer), rate);
            // The first look at the link, while there's nothing on it yet.
            self.peers.flow(peer, stream.check_every());
            streams.insert(peer, stream);
        }
        self.peers
            .send(peer, OutboundPacket::reliable(&screen, Priority::Control)?)
    }

    fn link(&self, peer: DeviceId) -> u64 {
        self.peers.link_number(peer).unwrap_or_default()
    }

    /// The bits for a stream that starts now, in the quality `peer` asked for. What its link
    /// took in the stream `before` it is remembered.
    fn rate(&self, peer: DeviceId, before: Option<&Stream>) -> Rate {
        let asked = lock(&self.asked).get(&peer).copied();
        let full = asked.unwrap_or_else(|| Quality::new(None, 1080, false).kbit);
        match before {
            Some(before) if before.link == self.link(peer) => before.rate.with_full(full),
            _ => Rate::new(full, self.over_internet(peer)),
        }
    }

    /// Sharer: a moment of sound for `peer`. Sound late by more than a moment is dropped
    /// rather than queued, so it never lags behind the picture (nor holds it up).
    pub fn audio(&self, peer: DeviceId, audio: &ScreenAudio) -> Result<()> {
        if !audio.usable() {
            return Err(CoreError::Violation("bad screen audio"));
        }
        self.require_link(peer)?;
        let (busy, light) = lock(&self.streams)
            .get(&peer)
            .map_or((false, false), |s| (s.is_waiting(), s.rate.light_sound()));
        if busy || self.peers.queued(peer, Priority::Interactive).unwrap_or(0) > MAX_AUDIO_BACKLOG {
            return Ok(());
        }
        let packet = if self.over_internet(peer) {
            let audio = lighter(audio, if light { 4 } else { 2 });
            OutboundPacket::unreliable(&audio, Priority::Interactive)?
        } else {
            OutboundPacket::unreliable(audio, Priority::Interactive)?
        };
        self.peers.send(peer, packet)
    }

    /// Sharer: one encoded frame. What it returns is for the encoder.
    ///
    /// A key frame first drops the frames still waiting, so the viewer jumps to the present
    /// instead of playing out a backlog.
    pub fn frame(&self, peer: DeviceId, frame: &ScreenFrame) -> Result<Feedback> {
        if frame.data.len() > MAX_FRAME {
            return Err(CoreError::Violation("screen frame too large"));
        }
        self.require_link(peer)?;
        if frame.config {
            // Codec setup must arrive.
            let packet = OutboundPacket::reliable(frame, Priority::Video)?;
            self.peers.send(peer, packet)?;
            return Ok(Feedback::default());
        }
        let now = Instant::now();
        let link = self.link(peer);
        let internet = self.over_internet(peer);
        let left = || self.peers.queued(peer, Priority::Video).unwrap_or(0);
        let mut streams = lock(&self.streams);
        let stream = streams
            .entry(peer)
            .or_insert_with(|| Stream::new(link, internet, self.rate(peer, None)));
        if stream.link != link {
            // The pictures still queued for the link this one replaces are gone.
            *stream = Stream::new(link, internet, stream.rate.on_another_link(internet));
        }
        let flow = self
            .peers
            .flow(peer, stream.check_every())
            .unwrap_or_default();
        let pass = stream.picture(frame.key, left(), flow, now);
        let feedback = Feedback {
            key_frame: pass == Pass::AskForKey,
            kbit: stream.rate.news(),
        };
        if let Some(kbit) = feedback.kbit {
            debug!(%peer, kbit, lag = ?flow.lag, "the screen's bitrate follows its link");
        }
        if pass == Pass::Send {
            if frame.key {
                self.peers.drop_unreliable(peer, Priority::Video);
            }
            // Pictures are worthless late: never resent.
            self.peers
                .send(peer, OutboundPacket::unreliable(frame, Priority::Video)?)?;
            stream.sent(left(), now);
        }
        Ok(feedback)
    }

    /// The device didn't come back in time, or without its streams: end them here too.
    fn gone(&self, peer: DeviceId) {
        // It may not have noticed any gap itself, and goes on: it hears of this when it's back.
        if lock(&self.streams).contains_key(&peer) {
            let _ = self.stopped(peer, "the connection was lost");
        }
        if self.watching().contains_key(&peer) {
            let _ = self.request(peer, ScreenAction::Stop);
        }
        self.host.disconnected(peer);
    }

    /// Sharer: the stream ended.
    pub fn stopped(&self, peer: DeviceId, reason: &str) -> Result<()> {
        lock(&self.streams).remove(&peer);
        lock(&self.asked).remove(&peer);
        let body = ScreenStopped {
            reason: reason.chars().take(200).collect(),
        };
        self.peers
            .send(peer, OutboundPacket::reliable(&body, Priority::Control)?)
    }
}

#[async_trait]
impl Plugin for ScreenPlugin {
    fn id(&self) -> &'static str {
        "screen"
    }

    fn incoming(&self) -> &'static [&'static str] {
        &[
            ScreenRequest::TYPE,
            ScreenStarted::TYPE,
            ScreenStopped::TYPE,
            ScreenFrame::TYPE,
            ScreenInput::TYPE,
            ScreenAudio::TYPE,
        ]
    }

    fn outgoing(&self) -> &'static [&'static str] {
        self.incoming()
    }

    async fn on_connected(&self, ctx: &PluginCtx) {
        if let Some(gap) = lock(&self.gaps).remove(&ctx.peer()) {
            gap.abort();
        }
        if let Some(before) = self.peers.insert(ctx)
            && !before.same_run(ctx)
        {
            self.gone(ctx.peer());
        }
        // A session that moved to Bluetooth mid-stream ends it on both sides. Between the
        // LAN and the relay it carries on, from a key frame. (No link at all: it's gone again
        // already, and the next one is still to come.)
        if ctx.transport().is_some_and(|t| !can_stream(Some(t))) {
            let from = ctx.peer_info();
            self.watching().remove(&from.id);
            self.host.stop_sharing(&from);
            self.host.stopped(&from, NOT_ON_BLUETOOTH);
        }
        // A screen being watched from home goes on over the internet as was chosen for there.
        self.keep_resolution(ctx.peer());
    }

    async fn on_packet(&self, ctx: &PluginCtx, packet: Envelope) {
        let from = ctx.peer_info();
        match packet.ty.as_str() {
            ScreenRequest::TYPE => match packet.body::<ScreenRequest>() {
                Ok(ScreenRequest {
                    action: ScreenAction::Start,
                    resolution,
                }) => {
                    let internet = ctx.transport() == Some(TransportKind::Relay);
                    let quality = Quality::new(resolution, self.host.usual_resolution(), internet);
                    lock(&self.asked).insert(from.id, quality.kbit);
                    let refused = if can_stream(ctx.transport()) {
                        let rate = self.rate(from.id, lock(&self.streams).get(&from.id));
                        let quality = Quality {
                            kbit: rate.kbit(),
                            ..quality
                        };
                        self.host.start_sharing(&from, quality).err()
                    } else {
                        Some(NOT_ON_BLUETOOTH.to_owned())
                    };
                    if let Some(reason) = refused
                        && let Ok(p) =
                            OutboundPacket::reliable(&ScreenStopped { reason }, Priority::Control)
                    {
                        let _ = ctx.send(p);
                    }
                }
                Ok(ScreenRequest {
                    action: ScreenAction::Stop,
                    ..
                }) => self.host.stop_sharing(&from),
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.request"),
            },
            ScreenInput::TYPE => match packet.body::<ScreenInput>() {
                Ok(input) => {
                    if let Some(input) = input.sanitized() {
                        self.host.input(&from, input);
                    }
                }
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.input"),
            },
            ScreenStarted::TYPE => match packet.body::<ScreenStarted>() {
                Ok(s) => {
                    if let Some(watched) = self.watching().get_mut(&from.id) {
                        watched.resizable = s.resizable;
                    }
                    self.host.started(
                        &from,
                        ScreenStarted {
                            width: s.width.min(8192),
                            height: s.height.min(8192),
                            ..s
                        },
                    );
                    // Its user may have taken a while to agree.
                    self.keep_resolution(from.id);
                }
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.started"),
            },
            ScreenFrame::TYPE => match packet.body::<ScreenFrame>() {
                Ok(f) if f.data.len() <= MAX_FRAME && can_stream(ctx.transport()) => {
                    self.host.frame(&from, f)
                }
                Ok(_) => {}
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.frame"),
            },
            ScreenAudio::TYPE => match packet.body::<ScreenAudio>() {
                Ok(a) if a.usable() && can_stream(ctx.transport()) => self.host.audio(&from, a),
                Ok(_) => {}
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.audio"),
            },
            ScreenStopped::TYPE => match packet.body::<ScreenStopped>() {
                Ok(s) => {
                    self.watching().remove(&from.id);
                    self.host.stopped(&from, &s.reason);
                }
                Err(e) => debug!(peer = %from.id, error = %e, "bad screen.stopped"),
            },
            _ => {}
        }
    }

    async fn on_disconnected(&self, peer: DeviceId) {
        let me = self.me.clone();
        let gap = tokio::spawn(async move {
            tokio::time::sleep(LINK_GAP).await;
            if let Some(me) = me.upgrade()
                && lock(&me.gaps).remove(&peer).is_some()
            {
                me.on_removed(peer).await;
            }
        });
        if let Some(earlier) = lock(&self.gaps).insert(peer, gap.abort_handle()) {
            earlier.abort();
        }
    }

    async fn on_removed(&self, peer: DeviceId) {
        if let Some(gap) = lock(&self.gaps).remove(&peer) {
            gap.abort();
        }
        self.gone(peer);
        self.peers.remove(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quality_follows_the_resolution_and_the_link() {
        let side = |resolution, usual, internet| {
            let q = Quality::new(resolution, usual, internet);
            (q.long_side, q.short_side)
        };
        // Left to the sharer.
        assert_eq!(side(None, 1080, false), (1920, 1080));
        assert_eq!(side(None, 720, false), (1280, 720));
        assert_eq!(side(None, 1080, true), (1280, 720));
        let mut lighter = [u32::MAX; 2];
        for r in RESOLUTIONS {
            for (internet, last) in [false, true].into_iter().zip(&mut lighter) {
                let q = Quality::new(Some(r), 1080, internet);
                assert_eq!(q.short_side, u32::from(r));
                assert_eq!(q, q.checked());
                assert!(q.kbit <= *last, "{r}p takes no more than a sharper one");
                *last = q.kbit;
            }
            let [home, away] = [false, true].map(|i| Quality::new(Some(r), 1080, i));
            assert!(away.kbit < home.kbit, "{r}p is lighter over the internet");
        }
        // What this version doesn't offer: the next one down, or the smallest.
        assert_eq!(side(Some(1440), 1080, true), (1920, 1080));
        assert_eq!(side(Some(900), 1080, false), (1280, 720));
        assert_eq!(side(Some(0), 1080, true), (640, 360));
    }

    #[test]
    fn pictures_fit_the_quality_and_keep_their_shape() {
        let fit = |r, w, h| Quality::new(Some(r), 1080, false).fit(w, h);
        assert_eq!(fit(1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit(1080, 3840, 2160), (1920, 1080));
        // A 16:10 laptop: 1200 rows are past what many phones decode.
        assert_eq!(fit(1080, 1920, 1200), (1728, 1080));
        assert_eq!(fit(1080, 2560, 1600), (1728, 1080));
        // Upright screens; small ones aren't enlarged.
        assert_eq!(fit(1080, 1200, 1920), (1080, 1728));
        assert_eq!(fit(1080, 1366, 768), (1360, 768));
        assert_eq!(fit(720, 1024, 600), (1024, 600));
        assert_eq!(fit(720, 1920, 1080), (1280, 720));
        assert_eq!(fit(720, 1080, 1920), (720, 1280));
        assert_eq!(fit(480, 1920, 1080), (848, 480));
        assert_eq!(fit(360, 1920, 1080), (640, 360));
        for (w, h) in [(1366, 767), (5120, 1440), (800, 600), (3000, 2000), (0, 1)] {
            for r in RESOLUTIONS {
                let q = Quality::new(Some(r), 1080, false);
                let (ow, oh) = q.fit(w, h);
                assert!(ow % 8 == 0 && oh % 8 == 0 && ow > 0 && oh > 0);
                assert!(
                    ow.max(oh) <= q.long_side && ow.min(oh) <= q.short_side,
                    "{w}x{h} at {r}p -> {ow}x{oh}"
                );
            }
        }
    }

    /// Pairly 1.1.3 and older know neither the resolution nor whether it can change.
    #[test]
    fn older_versions_are_understood() {
        #[derive(Serialize, Deserialize)]
        struct OldRequest {
            action: ScreenAction,
        }
        impl PacketBody for OldRequest {
            const TYPE: &'static str = ScreenRequest::TYPE;
        }
        #[derive(Serialize, Deserialize)]
        struct OldStarted {
            width: u32,
            height: u32,
            live: bool,
        }
        impl PacketBody for OldStarted {
            const TYPE: &'static str = ScreenStarted::TYPE;
        }
        let action = ScreenAction::Start;
        let packet = Envelope::new(1, true, &OldRequest { action });
        let read = packet.and_then(|p| p.body::<ScreenRequest>());
        assert!(read.is_ok_and(|r| r.resolution.is_none()));
        let resolution = Some(1080);
        let packet = Envelope::new(1, true, &ScreenRequest { action, resolution });
        assert!(packet.and_then(|p| p.body::<OldRequest>()).is_ok());
        let started = OldStarted {
            width: 1280,
            height: 720,
            live: true,
        };
        let read = Envelope::new(1, true, &started).and_then(|p| p.body::<ScreenStarted>());
        assert!(read.is_ok_and(|s| s.live && !s.resizable));
    }

    #[test]
    fn internet_sound_is_mono_at_half_the_rate() {
        // 48 kHz stereo, two frames: (100, 300) and (500, 700).
        let data = [100_i16, 300, 500, 700]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let stereo = ScreenAudio {
            rate: 48_000,
            channels: 2,
            data,
        };
        let light = lighter(&stereo, 2);
        assert_eq!((light.rate, light.channels), (24_000, 1));
        assert_eq!(light.data, 400_i16.to_le_bytes());
        assert!(light.usable());
        // 20 ms, for a very slow link.
        let piece = ScreenAudio {
            data: stereo.data.repeat(480),
            ..stereo
        };
        let light = lighter(&piece, 4);
        assert_eq!((light.rate, light.channels), (12_000, 1));
        assert_eq!(light.data, 400_i16.to_le_bytes().repeat(240));
        // Already mono at a low rate: unchanged.
        let speech = ScreenAudio {
            rate: 16_000,
            channels: 1,
            data: vec![1, 0, 2, 0],
        };
        let speech = lighter(&speech, 4);
        assert_eq!((speech.rate, speech.data), (16_000, vec![1, 0, 2, 0]));
    }
}
