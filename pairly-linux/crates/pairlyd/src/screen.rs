//! Screen sharing, both ways.
//!
//! **A phone's screen on this PC:** asking for it starts `pairly-gtk --screen` (the viewer),
//! the phone's video goes to it, and what you do in its window goes back to the phone. Frames
//! pass through a short queue: if the viewer falls behind, frames are dropped up to the next key
//! frame rather than piling up. Closing the window stops the phone's sharing; the phone stopping (or leaving)
//! tells the window why.
//!
//! **This PC's screen on a phone or another PC:** one asking starts `pairly-gtk --cast` (the
//! desktop's screen-sharing portal decides which screen, asking the first time), its H.264
//! frames go to the viewer, and a phone's touches (or a PC's mouse and keyboard) become
//! clicks, drags, scrolling and typing here. A notification shows while it lasts.
//! `[screen] share_with_phones = false` turns it off.
//!
//! Whoever watches picks the resolution: the viewer has a menu for it, and the choice is
//! remembered here, one for the internet and one for local networks.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use pairly_core::{DeviceId, PeerInfo};
use pairly_plugins::input::{
    ButtonAction, InputHost, KeyInput, Modifiers, MouseButton, PointerButton, SpecialKey,
};
use pairly_plugins::screen::{
    Feedback, Quality, RESOLUTIONS, ScreenAction, ScreenAudio, ScreenFrame, ScreenHost,
    ScreenInput, ScreenKey, ScreenPlugin, ScreenStarted, SwipeDirection, TouchAction,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// About half a second of video.
const QUEUE_FRAMES: usize = 16;
/// Scroll per mouse wheel step from a viewing PC (in the input backends' pixels).
const WHEEL_STEP: f32 = 20.0;

const STARTED: u8 = 1;
const FRAME: u8 = 2;
const STOPPED: u8 = 3;
/// Sound: `[rate u32][channels u8][16-bit samples]`, both from the recorder and to the viewer.
const AUDIO: u8 = 4;

struct Viewer {
    tx: SyncSender<Vec<u8>>,
    /// Tells this viewer apart from a newer one for the same phone.
    id: u64,
    /// It missed a frame: the next ones can't be decoded until a key frame.
    skipping: Arc<AtomicBool>,
}

/// What a message to the viewer is, for when its queue is full.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Must arrive: the start, the end and codec setup.
    Needed,
    /// A picture that decoding can start from.
    KeyFrame,
    /// A picture that needs the ones before it.
    Frame,
    Sound,
}

/// This PC's screen being sent to a phone.
struct Cast {
    stdin: ChildStdin,
    /// The shared monitor: its place in the desktop and its height (for scrolling).
    monitor: (i32, i32),
    height: u32,
    /// Its notification was sent, and what it is.
    notified: bool,
    notification: Option<u32>,
    /// A viewing PC's mouse buttons held down here (let go when the sharing ends).
    held: Vec<MouseButton>,
}

/// The resolution chosen for watching other screens on a local network and over the internet
/// (one of [`RESOLUTIONS`]; `None`: automatic).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Resolutions {
    local: Option<u16>,
    internet: Option<u16>,
}

impl Resolutions {
    fn load(file: &Path) -> Self {
        let saved: Self = std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let known = |r: &u16| RESOLUTIONS.contains(r);
        Self {
            local: saved.local.filter(known),
            internet: saved.internet.filter(known),
        }
    }

    fn save(self, file: &Path) {
        let written = serde_json::to_vec_pretty(&self)
            .map_err(std::io::Error::other)
            .and_then(|json| std::fs::write(file, json));
        if let Err(e) = written {
            warn!(file = %file.display(), error = %e, "can't save the screen resolution");
        }
    }

    fn on(&mut self, internet: bool) -> &mut Option<u16> {
        if internet {
            &mut self.internet
        } else {
            &mut self.local
        }
    }
}

#[derive(Default)]
pub struct LinuxScreen {
    viewers: Mutex<HashMap<DeviceId, Viewer>>,
    resolutions: Mutex<Resolutions>,
    casts: Mutex<HashMap<DeviceId, Cast>>,
    next_id: Mutex<u64>,
    plugin: OnceLock<Weak<ScreenPlugin>>,
    /// Set at startup (see [`LinuxScreen::setup`]).
    sharing: OnceLock<Sharing>,
    /// Itself, for work finished on other tasks.
    this: OnceLock<Weak<Self>>,
}

/// What sharing this PC's screen needs.
struct Sharing {
    allowed: bool,
    input: Arc<crate::input::LinuxInput>,
    token_file: PathBuf,
    resolutions_file: PathBuf,
    conn: zbus::Connection,
    runtime: tokio::runtime::Handle,
}

fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(kind);
    out.extend_from_slice(&u32::try_from(payload.len()).unwrap_or(0).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

impl LinuxScreen {
    pub fn new() -> Arc<Self> {
        let screen = Arc::new(Self::default());
        let _ = screen.this.set(Arc::downgrade(&screen));
        screen
    }

    pub fn set_plugin(&self, plugin: &Arc<ScreenPlugin>) {
        let _ = self.plugin.set(Arc::downgrade(plugin));
    }

    /// Enable sharing this PC's screen with phones (call once at startup).
    pub fn setup(
        &self,
        allowed: bool,
        input: Arc<crate::input::LinuxInput>,
        data_dir: &Path,
        conn: zbus::Connection,
    ) {
        let resolutions_file = data_dir.join("screen-resolution.json");
        *self.resolutions() = Resolutions::load(&resolutions_file);
        let _ = self.sharing.set(Sharing {
            allowed,
            input,
            token_file: data_dir.join("screencast-token"),
            resolutions_file,
            conn,
            runtime: tokio::runtime::Handle::current(),
        });
    }

    fn casts(&self) -> MutexGuard<'_, HashMap<DeviceId, Cast>> {
        self.casts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn resolutions(&self) -> MutexGuard<'_, Resolutions> {
        self.resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The resolution was picked in `peer`'s viewer: remembered for links like this one, and
    /// the screens being watched change to it.
    fn choose_resolution(&self, plugin: &ScreenPlugin, peer: DeviceId, resolution: Option<u16>) {
        let internet = plugin.over_internet(peer);
        info!(device = %peer, resolution, internet, "another screen resolution");
        let chosen = {
            let mut resolutions = self.resolutions();
            *resolutions.on(internet) = resolution;
            *resolutions
        };
        if let Some(sharing) = self.sharing.get() {
            chosen.save(&sharing.resolutions_file);
        }
        plugin.resolution_changed();
    }

    /// A device asks to see this screen: start recording, or change the recording it watches.
    fn start_cast(self: &Arc<Self>, from: &PeerInfo, quality: Quality) -> Result<(), String> {
        let sharing = self.sharing.get().ok_or("screen sharing isn't ready")?;
        if !sharing.allowed {
            return Err(
                "this PC doesn't share its screen ([screen] share_with_phones = false)".into(),
            );
        }
        let Quality {
            long_side,
            short_side,
            fps,
            kbit,
        } = quality;
        let quality = format!("{long_side} {short_side} {fps} {kbit}");
        if let Some(cast) = self.casts().get_mut(&from.id) {
            info!(device = %from.id, quality, "changing the shared screen's video");
            return writeln!(cast.stdin, "quality {quality}").map_err(|e| e.to_string());
        }
        let mut child = crate::desktop_env::command(crate::laser::gtk_binary())
            .arg("--cast")
            .arg(&sharing.token_file)
            .args(["--quality", &quality])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't start screen recording: {e}"))?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(i), Some(o)) => (i, o),
            _ => return Err("can't talk to the screen recorder".into()),
        };
        self.casts().insert(
            from.id,
            Cast {
                stdin,
                monitor: (0, 0),
                height: 1080,
                notified: false,
                notification: None,
                held: Vec::new(),
            },
        );
        info!(device = %from.id, quality, "sharing this PC's screen");
        let this = Arc::downgrade(self);
        let peer = from.clone();
        std::thread::Builder::new()
            .name("pairly-cast".into())
            .spawn(move || {
                let mut out = BufReader::new(stdout);
                let mut said_stop = false;
                while let Some((kind, body)) = read_message(&mut out) {
                    let Some(this) = this.upgrade() else { break };
                    said_stop |= this.handle_cast_message(&peer, kind, body);
                }
                let _ = child.wait();
                if let Some(this) = this.upgrade() {
                    this.end_cast(
                        &peer,
                        (!said_stop).then_some("the screen recording stopped"),
                    );
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// A message from the recorder; true if it said it stopped.
    fn handle_cast_message(&self, peer: &PeerInfo, kind: u8, body: Vec<u8>) -> bool {
        let Some(plugin) = self.plugin() else {
            return false;
        };
        match kind {
            STARTED if body.len() >= 24 => {
                let num = |i: usize| [body[i], body[i + 1], body[i + 2], body[i + 3]];
                let (w, h) = (u32::from_be_bytes(num(0)), u32::from_be_bytes(num(4)));
                let at = (i32::from_be_bytes(num(8)), i32::from_be_bytes(num(12)));
                let height = u32::from_be_bytes(num(20));
                let mut notified = true;
                if let Some(cast) = self.casts().get_mut(&peer.id) {
                    cast.monitor = at;
                    cast.height = height.max(1);
                    notified = std::mem::replace(&mut cast.notified, true);
                }
                if !notified {
                    self.notify_cast(peer);
                }
                let screen = ScreenStarted {
                    width: w,
                    height: h,
                    live: false,
                    resizable: true,
                };
                if let Err(e) = plugin.started(peer.id, screen) {
                    warn!(device = %peer.id, error = %e, "can't start sharing the screen");
                }
                false
            }
            FRAME if !body.is_empty() => {
                let frame = ScreenFrame {
                    key: body[0] & 1 != 0,
                    config: false,
                    data: body[1..].to_vec(),
                };
                // What the link asks of the encoder: a key frame to go on from after it fell
                // behind, or fewer bits (and more again later).
                let feedback = plugin.frame(peer.id, &frame).unwrap_or_default();
                if feedback != Feedback::default()
                    && let Some(cast) = self.casts().get_mut(&peer.id)
                {
                    if let Some(kbit) = feedback.kbit {
                        info!(device = %peer.id, kbit, "the shared screen's bitrate follows the link");
                        let _ = writeln!(cast.stdin, "bitrate {kbit}");
                    }
                    if feedback.key_frame {
                        let _ = writeln!(cast.stdin, "key");
                    }
                }
                false
            }
            STOPPED => {
                self.end_cast(peer, Some(&String::from_utf8_lossy(&body)));
                true
            }
            AUDIO if body.len() > 5 => {
                let audio = ScreenAudio {
                    rate: u32::from_be_bytes([body[0], body[1], body[2], body[3]]),
                    channels: body[4],
                    data: body[5..].to_vec(),
                };
                let _ = plugin.audio(peer.id, &audio);
                false
            }
            _ => false,
        }
    }

    /// The sharing ended: tell the phone (with `reason`) and take the notification down.
    fn end_cast(&self, peer: &PeerInfo, reason: Option<&str>) {
        let Some(cast) = self.casts().remove(&peer.id) else {
            return;
        };
        info!(device = %peer.id, reason, "stopped sharing this PC's screen");
        if let Some(sharing) = self.sharing.get() {
            for button in cast.held {
                sharing.input.press(PointerButton {
                    button,
                    action: ButtonAction::Release,
                });
            }
        }
        if let (Some(reason), Some(plugin)) = (reason, self.plugin()) {
            let _ = plugin.stopped(peer.id, reason);
        }
        if let (Some(id), Some(sharing)) = (cast.notification, self.sharing.get()) {
            let conn = sharing.conn.clone();
            sharing
                .runtime
                .spawn(async move { crate::notifications::close(&conn, id).await });
        }
    }

    /// "Your screen is being shared": shown for as long as it is.
    fn notify_cast(&self, peer: &PeerInfo) {
        let Some(sharing) = self.sharing.get() else {
            return;
        };
        let (conn, name, me) = (sharing.conn.clone(), peer.name.clone(), peer.id);
        let screen = self.weak_self();
        sharing.runtime.spawn(async move {
            let id = crate::notifications::notify(
                &conn,
                &format!("Sharing your screen with {name}"),
                "It can see your screen and control the mouse and keyboard",
                &[],
                true,
            )
            .await;
            if let Some(screen) = screen.and_then(|w| w.upgrade())
                && let Some(cast) = screen.casts().get_mut(&me)
            {
                cast.notification = id;
            }
        });
    }

    fn weak_self(&self) -> Option<Weak<Self>> {
        self.this.get().cloned()
    }

    /// The viewer's touches and keys (a phone) or mouse and keyboard (a PC), as this PC's
    /// pointer and keyboard.
    fn control(&self, from: &PeerInfo, input: ScreenInput) {
        let Some(sharing) = self.sharing.get() else {
            return;
        };
        let Some((monitor, height)) = self.casts().get(&from.id).map(|c| (c.monitor, c.height))
        else {
            return;
        };
        let pc = &sharing.input;
        let click = |button| {
            pc.press(PointerButton {
                button,
                action: ButtonAction::Click,
            });
        };
        match input {
            ScreenInput::Tap { x, y } => {
                pc.place(monitor, x, y);
                click(MouseButton::Left);
            }
            ScreenInput::LongPress { x, y } => {
                pc.place(monitor, x, y);
                click(MouseButton::Right);
            }
            ScreenInput::Swipe {
                points,
                duration_ms,
            } => {
                // Hold the button while moving through the points, at the swipe's pace.
                let pc = pc.clone();
                std::thread::spawn(move || {
                    let step = std::time::Duration::from_millis(
                        u64::from(duration_ms) / points.len().max(1) as u64,
                    );
                    let mut points = points.into_iter();
                    let Some((x, y)) = points.next() else { return };
                    pc.place(monitor, x, y);
                    let button = |action| PointerButton {
                        button: MouseButton::Left,
                        action,
                    };
                    pc.press(button(ButtonAction::Press));
                    for (x, y) in points {
                        std::thread::sleep(step.min(std::time::Duration::from_millis(40)));
                        pc.place(monitor, x, y);
                    }
                    pc.press(button(ButtonAction::Release));
                });
            }
            // Two fingers: the content follows them (as on a touch screen).
            ScreenInput::Scroll { dx, dy } => {
                let px = height as f32;
                pc.scroll(-dx * px, -dy * px);
            }
            ScreenInput::Key { key } => {
                let special = match key {
                    ScreenKey::Back => SpecialKey::Escape,
                    ScreenKey::Enter => SpecialKey::Enter,
                    ScreenKey::Backspace => SpecialKey::Backspace,
                    ScreenKey::Delete => SpecialKey::Delete,
                    ScreenKey::Left => SpecialKey::Left,
                    ScreenKey::Right => SpecialKey::Right,
                    ScreenKey::Up => SpecialKey::Up,
                    ScreenKey::Down => SpecialKey::Down,
                    ScreenKey::Home | ScreenKey::Recents => return,
                };
                pc.key(
                    from,
                    &KeyInput {
                        text: None,
                        key: Some(special),
                        modifiers: Modifiers::default(),
                    },
                );
            }
            ScreenInput::Text { text } => pc.key(
                from,
                &KeyInput {
                    text: Some(text),
                    key: None,
                    modifiers: Modifiers::default(),
                },
            ),
            // Another PC's mouse and keyboard.
            ScreenInput::Pointer { x, y } => pc.place(monitor, x, y),
            ScreenInput::Button {
                x,
                y,
                button,
                action,
            } => {
                if let Some(cast) = self.casts().get_mut(&from.id) {
                    cast.held.retain(|b| *b != button);
                    if action == ButtonAction::Press {
                        cast.held.push(button);
                    }
                }
                pc.place(monitor, x, y);
                pc.press(PointerButton { button, action });
            }
            ScreenInput::Wheel { dx, dy } => pc.scroll(dx * WHEEL_STEP, dy * WHEEL_STEP),
            // A finger as it moves: the left button (this PC doesn't ask for these).
            ScreenInput::Touch { action, x, y } => self.control(
                from,
                match action {
                    TouchAction::Move => ScreenInput::Pointer { x, y },
                    TouchAction::Down => ScreenInput::Button {
                        x,
                        y,
                        button: MouseButton::Left,
                        action: ButtonAction::Press,
                    },
                    TouchAction::Up | TouchAction::Cancel => ScreenInput::Button {
                        x,
                        y,
                        button: MouseButton::Left,
                        action: ButtonAction::Release,
                    },
                },
            ),
            ScreenInput::ScrollAt { x, y, dx, dy } => {
                pc.place(monitor, x, y);
                pc.scroll(dx * WHEEL_STEP, dy * WHEEL_STEP);
            }
            ScreenInput::Combo {
                key,
                text,
                modifiers,
            } => pc.key(
                from,
                &KeyInput {
                    text,
                    key,
                    modifiers,
                },
            ),
            ScreenInput::Gesture { direction, .. } => match gesture_action(direction) {
                Some(GestureAction::Keys(key, modifiers)) => pc.key(
                    from,
                    &KeyInput {
                        text: None,
                        key,
                        modifiers,
                    },
                ),
                Some(GestureAction::Hyprland(workspace)) => hyprland_workspace(workspace),
                None => {}
            },
        }
    }

    fn plugin(&self) -> Option<Arc<ScreenPlugin>> {
        self.plugin.get().and_then(Weak::upgrade)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<DeviceId, Viewer>> {
        self.viewers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Open the viewer for `peer` (named `name`; `pc`: another PC, controlled with the mouse
    /// and keyboard rather than touches) and ask it to share. The window opens right away;
    /// asking may take a few seconds (see [`Self::ask`]).
    pub async fn open(
        self: &Arc<Self>,
        peer: DeviceId,
        name: &str,
        pc: bool,
    ) -> Result<(), String> {
        let plugin = self.plugin().ok_or("screen sharing isn't running")?;
        // Not over Bluetooth: say so instead of opening a window.
        plugin.require_link(peer).map_err(|e| e.to_string())?;
        if !self.lock().contains_key(&peer) {
            self.open_viewer(peer, name, pc)?;
        }
        self.ask(peer, pc).await
    }

    /// Ask `peer` to share its screen, if its viewer is still open once that's possible: a
    /// phone plugged in with USB debugging first gets the screen helper, to share without its
    /// prompt and take touches as they happen.
    async fn ask(&self, peer: DeviceId, pc: bool) -> Result<(), String> {
        if !pc {
            pairly_plugins::screen_helper::start_helpers(|| {
                crate::sandbox::host_tokio_command("adb")
            })
            .await;
        }
        if !self.lock().contains_key(&peer) {
            return Ok(()); // closed meanwhile
        }
        let asked = self
            .plugin()
            .ok_or("screen sharing isn't running".to_owned())
            .and_then(|p| {
                p.request(peer, ScreenAction::Start)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = &asked {
            self.to_viewer(peer, message(STOPPED, e.as_bytes()), Kind::Needed);
        }
        asked
    }

    fn open_viewer(self: &Arc<Self>, peer: DeviceId, name: &str, pc: bool) -> Result<(), String> {
        let mut child = crate::desktop_env::command(crate::laser::gtk_binary())
            .args(["--screen", name])
            .args(pc.then_some("--pc"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't open the viewer: {e}"))?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(i), Some(o)) => (i, o),
            _ => return Err("can't talk to the viewer".into()),
        };
        let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE_FRAMES);
        let id = {
            let mut n = self.next_id.lock().unwrap_or_else(PoisonError::into_inner);
            *n += 1;
            *n
        };
        let viewer = Viewer {
            tx,
            id,
            skipping: Arc::default(),
        };
        self.lock().insert(peer, viewer);
        let runtime = tokio::runtime::Handle::current();
        info!(device = %peer, "showing the device's screen");

        std::thread::Builder::new()
            .name("pairly-screen-out".into())
            .spawn(move || write_loop(stdin, &rx))
            .map_err(|e| e.to_string())?;
        let this = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("pairly-screen-in".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let Some(this) = this.upgrade() else { break };
                    if line.trim() == "start" {
                        // "Try Again" in the window.
                        runtime.spawn(async move { this.ask(peer, pc).await });
                    } else {
                        this.handle_viewer_line(peer, &line);
                    }
                }
                let _ = child.wait();
                // The window closed: stop the phone's sharing, unless a newer viewer took over.
                if let Some(this) = this.upgrade() {
                    let mut viewers = this.lock();
                    if viewers.get(&peer).is_some_and(|v| v.id == id) {
                        viewers.remove(&peer);
                        drop(viewers);
                        if let Some(plugin) = this.plugin() {
                            let _ = plugin.request(peer, ScreenAction::Stop);
                        }
                        info!(device = %peer, "screen viewer closed");
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// A line from the viewer: something to do on the phone.
    fn handle_viewer_line(&self, peer: DeviceId, line: &str) {
        let Some(plugin) = self.plugin() else { return };
        let input = match parse_input(line) {
            Some(i) => i,
            None => {
                if line.trim() == "stop" {
                    let _ = plugin.request(peer, ScreenAction::Stop);
                } else if let Some(resolution) = parse_resolution(line) {
                    self.choose_resolution(&plugin, peer, resolution);
                }
                return;
            }
        };
        if let Err(e) = plugin.input(peer, input) {
            debug!(device = %peer, error = %e, "screen input not sent");
        }
    }

    /// Queue a message for `peer`'s viewer. If it's behind, needed ones wait, sound is dropped,
    /// and a dropped frame takes the ones that build on it along.
    fn to_viewer(&self, peer: DeviceId, msg: Vec<u8>, kind: Kind) {
        let (tx, skipping) = match self.lock().get(&peer) {
            Some(v) => (v.tx.clone(), v.skipping.clone()),
            None => return,
        };
        if kind == Kind::Frame && skipping.load(Ordering::Relaxed) {
            return;
        }
        match tx.try_send(msg) {
            Ok(()) if kind == Kind::KeyFrame => skipping.store(false, Ordering::Relaxed),
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(msg)) => match kind {
                Kind::Needed => {
                    let _ = tx.send(msg);
                }
                Kind::KeyFrame | Kind::Frame => skipping.store(true, Ordering::Relaxed),
                Kind::Sound => {}
            },
        }
    }
}

fn write_loop(mut stdin: ChildStdin, rx: &std::sync::mpsc::Receiver<Vec<u8>>) {
    while let Ok(msg) = rx.recv() {
        if stdin.write_all(&msg).and_then(|()| stdin.flush()).is_err() {
            break;
        }
    }
}

/// `resolution auto|1080|720|…`: another one was picked in the viewer.
fn parse_resolution(line: &str) -> Option<Option<u16>> {
    match line.trim().strip_prefix("resolution ")? {
        "auto" => Some(None),
        r => r.parse().ok().filter(|r| RESOLUTIONS.contains(r)).map(Some),
    }
}

/// `tap x y`, `long x y`, `swipe ms x y x y…`, `key back|home|recents|enter|backspace`,
/// `text …`, `paste …` (`\n` for a line break, `\\` for a backslash) and, when it takes them
/// live, `touch down|move|up|cancel x y`, `scroll x y dx dy` (a phone's screen); `move x y`, `button left|right|middle press|release|click x y`,
/// `wheel dx dy`, `combo ctrl+alt+shift+super|- [key <name>|text <text>]` (a PC's).
fn parse_input(line: &str) -> Option<ScreenInput> {
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    let nums = || -> Vec<f32> {
        rest.split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect()
    };
    Some(match word {
        "tap" | "long" => {
            let n = nums();
            let (x, y) = (*n.first()?, *n.get(1)?);
            if word == "tap" {
                ScreenInput::Tap { x, y }
            } else {
                ScreenInput::LongPress { x, y }
            }
        }
        "swipe" => {
            let n = nums();
            let (ms, coords) = n.split_first()?;
            ScreenInput::Swipe {
                points: coords
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[x, y]| (*x, *y))
                    .collect(),
                duration_ms: ms.max(0.0) as u32,
            }
        }
        "key" => ScreenInput::Key {
            key: match rest.trim() {
                "back" => ScreenKey::Back,
                "home" => ScreenKey::Home,
                "recents" => ScreenKey::Recents,
                "enter" => ScreenKey::Enter,
                "backspace" => ScreenKey::Backspace,
                "delete" => ScreenKey::Delete,
                "left" => ScreenKey::Left,
                "right" => ScreenKey::Right,
                "up" => ScreenKey::Up,
                "down" => ScreenKey::Down,
                _ => return None,
            },
        },
        "text" if !rest.is_empty() => ScreenInput::Text {
            text: rest.to_owned(),
        },
        "paste" if !rest.is_empty() => ScreenInput::Text {
            text: unescape(rest),
        },
        "touch" => {
            let (action, at) = rest.split_once(' ')?;
            let action = match action {
                "down" => TouchAction::Down,
                "move" => TouchAction::Move,
                "up" => TouchAction::Up,
                "cancel" => TouchAction::Cancel,
                _ => return None,
            };
            let (x, y) = at.split_once(' ')?;
            ScreenInput::Touch {
                action,
                x: x.parse().ok()?,
                y: y.parse().ok()?,
            }
        }
        "scroll" => {
            let n = nums();
            let &[x, y, dx, dy] = n.as_slice() else {
                return None;
            };
            ScreenInput::ScrollAt { x, y, dx, dy }
        }
        "move" => {
            let n = nums();
            ScreenInput::Pointer {
                x: *n.first()?,
                y: *n.get(1)?,
            }
        }
        "button" => {
            let mut words = rest.splitn(3, ' ');
            let button = match words.next()? {
                "left" => MouseButton::Left,
                "right" => MouseButton::Right,
                "middle" => MouseButton::Middle,
                _ => return None,
            };
            let action = match words.next()? {
                "press" => ButtonAction::Press,
                "release" => ButtonAction::Release,
                "click" => ButtonAction::Click,
                _ => return None,
            };
            let n: Vec<f32> = words
                .next()?
                .split_whitespace()
                .filter_map(|w| w.parse().ok())
                .collect();
            ScreenInput::Button {
                x: *n.first()?,
                y: *n.get(1)?,
                button,
                action,
            }
        }
        "wheel" => {
            let n = nums();
            ScreenInput::Wheel {
                dx: *n.first()?,
                dy: *n.get(1)?,
            }
        }
        "combo" => parse_combo(rest)?,
        // `gesture 4 left`: a touchpad swipe in Control mode.
        "gesture" => {
            let (fingers, direction) = rest.split_once(' ')?;
            ScreenInput::Gesture {
                fingers: fingers.parse().ok()?,
                direction: match direction {
                    "left" => SwipeDirection::Left,
                    "right" => SwipeDirection::Right,
                    "up" => SwipeDirection::Up,
                    "down" => SwipeDirection::Down,
                    _ => return None,
                },
            }
        }
        _ => return None,
    })
}

/// A viewer's `paste` text: `\n` is a line break and `\\` a backslash.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// What this desktop does for a swipe made on another PC's viewer.
#[derive(Debug, PartialEq, Eq)]
enum GestureAction {
    /// A shortcut (a special key, or none: the modifiers tapped alone).
    Keys(Option<SpecialKey>, Modifiers),
    /// Hyprland: go to this workspace (`e+1`: the next one).
    Hyprland(&'static str),
}

/// Fingers moving left show the next workspace, as on a touchpad here; up shows them all.
fn gesture_action(direction: SwipeDirection) -> Option<GestureAction> {
    let desktop = crate::desktop_env::vars()
        .into_iter()
        .find(|(k, _)| k == "XDG_CURRENT_DESKTOP")
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();
    gesture_for(&desktop, direction)
}

fn gesture_for(desktop: &str, direction: SwipeDirection) -> Option<GestureAction> {
    use GestureAction::{Hyprland, Keys};
    use SwipeDirection::{Down, Left, Right, Up};
    let mods = |ctrl, alt, logo| Modifiers {
        ctrl,
        alt,
        shift: false,
        logo,
    };
    Some(if desktop.contains("hyprland") {
        match direction {
            Left => Hyprland("e+1"),
            Right => Hyprland("e-1"),
            Up | Down => return None,
        }
    } else if desktop.contains("gnome") {
        match direction {
            Left => Keys(Some(SpecialKey::PageDown), mods(false, false, true)),
            Right => Keys(Some(SpecialKey::PageUp), mods(false, false, true)),
            // The overview.
            Up => Keys(None, mods(false, false, true)),
            Down => return None,
        }
    } else if desktop.contains("kde") {
        match direction {
            Left => Keys(Some(SpecialKey::Right), mods(true, false, true)),
            Right => Keys(Some(SpecialKey::Left), mods(true, false, true)),
            Up | Down => return None,
        }
    } else {
        // Xfce, Cinnamon, MATE and most others.
        match direction {
            Left => Keys(Some(SpecialKey::Right), mods(true, true, false)),
            Right => Keys(Some(SpecialKey::Left), mods(true, true, false)),
            Up | Down => return None,
        }
    })
}

/// Switch Hyprland's workspace (the Lua configuration's syntax, else the older one).
fn hyprland_workspace(workspace: &'static str) {
    std::thread::spawn(move || {
        let lua = format!("hl.dsp.focus({{ workspace = \"{workspace}\" }})");
        let ok = crate::desktop_env::command("hyprctl")
            .args(["dispatch", &lua])
            .output()
            .is_ok_and(|o| {
                o.status.success() && !String::from_utf8_lossy(&o.stdout).contains("rror")
            });
        if !ok {
            let _ = crate::desktop_env::command("hyprctl")
                .args(["dispatch", "workspace", workspace])
                .output();
        }
    });
}

/// `ctrl+shift key f5`, `ctrl text c`, `super` (the Windows key alone), `- key enter`.
fn parse_combo(rest: &str) -> Option<ScreenInput> {
    let (mods, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    let mut modifiers = Modifiers::default();
    for m in mods.split('+') {
        match m {
            "ctrl" => modifiers.ctrl = true,
            "alt" => modifiers.alt = true,
            "shift" => modifiers.shift = true,
            "super" => modifiers.logo = true,
            "-" => {}
            _ => return None,
        }
    }
    let (mut key, mut text) = (None, None);
    match rest.split_once(' ').unwrap_or((rest, "")) {
        ("key", name) => key = Some(special_key(name)?),
        ("text", t) if !t.is_empty() => text = Some(t.to_owned()),
        ("", "") => {}
        _ => return None,
    }
    Some(ScreenInput::Combo {
        key,
        text,
        modifiers,
    })
}

fn special_key(name: &str) -> Option<SpecialKey> {
    Some(match name {
        "enter" => SpecialKey::Enter,
        "backspace" => SpecialKey::Backspace,
        "delete" => SpecialKey::Delete,
        "tab" => SpecialKey::Tab,
        "escape" => SpecialKey::Escape,
        "left" => SpecialKey::Left,
        "right" => SpecialKey::Right,
        "up" => SpecialKey::Up,
        "down" => SpecialKey::Down,
        "home" => SpecialKey::Home,
        "end" => SpecialKey::End,
        "page_up" => SpecialKey::PageUp,
        "page_down" => SpecialKey::PageDown,
        "space" => SpecialKey::Space,
        "volume_up" => SpecialKey::VolumeUp,
        "volume_down" => SpecialKey::VolumeDown,
        "mute" => SpecialKey::Mute,
        f => SpecialKey::F(
            f.strip_prefix('f')?
                .parse()
                .ok()
                .filter(|n| (1..=24).contains(n))?,
        ),
    })
}

/// One `[kind][length][payload]` message from the recorder.
fn read_message(r: &mut impl std::io::Read) -> Option<(u8, Vec<u8>)> {
    let mut head = [0_u8; 5];
    r.read_exact(&mut head).ok()?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > 4 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0_u8; len];
    r.read_exact(&mut body).ok()?;
    Some((head[0], body))
}

impl ScreenHost for LinuxScreen {
    fn start_sharing(&self, from: &PeerInfo, quality: Quality) -> Result<(), String> {
        let this = self
            .this
            .get()
            .and_then(Weak::upgrade)
            .ok_or("screen sharing isn't ready")?;
        this.start_cast(from, quality)
    }

    fn stop_sharing(&self, from: &PeerInfo) {
        if let Some(cast) = self.casts().get_mut(&from.id) {
            let _ = writeln!(cast.stdin, "stop");
        }
    }

    fn input(&self, from: &PeerInfo, input: ScreenInput) {
        self.control(from, input);
    }

    fn resolution(&self, internet: bool) -> Option<u16> {
        *self.resolutions().on(internet)
    }

    fn started(&self, from: &PeerInfo, screen: ScreenStarted) {
        let ScreenStarted {
            width,
            height,
            live,
            resizable,
        } = screen;
        let internet = self.plugin().is_some_and(|p| p.over_internet(from.id));
        info!(device = %from.id, width, height, live, resizable, internet, "watching the device's screen");
        let mut started = width.to_be_bytes().to_vec();
        started.extend_from_slice(&height.to_be_bytes());
        started.extend_from_slice(&[u8::from(live), u8::from(resizable)]);
        let chosen = self.resolution(internet).filter(|_| resizable).unwrap_or(0);
        started.extend_from_slice(&chosen.to_be_bytes());
        self.to_viewer(from.id, message(STARTED, &started), Kind::Needed);
    }

    fn frame(&self, from: &PeerInfo, frame: ScreenFrame) {
        let mut payload = Vec::with_capacity(1 + frame.data.len());
        payload.push(u8::from(frame.key || frame.config));
        payload.extend_from_slice(&frame.data);
        let kind = if frame.config {
            Kind::Needed
        } else if frame.key {
            Kind::KeyFrame
        } else {
            Kind::Frame
        };
        self.to_viewer(from.id, message(FRAME, &payload), kind);
    }

    fn audio(&self, from: &PeerInfo, audio: ScreenAudio) {
        let mut payload = Vec::with_capacity(5 + audio.data.len());
        payload.extend_from_slice(&audio.rate.to_be_bytes());
        payload.push(audio.channels);
        payload.extend_from_slice(&audio.data);
        self.to_viewer(from.id, message(AUDIO, &payload), Kind::Sound);
    }

    fn stopped(&self, from: &PeerInfo, reason: &str) {
        if self.lock().contains_key(&from.id) {
            warn!(device = %from.id, reason, "the phone stopped sharing its screen");
            self.to_viewer(from.id, message(STOPPED, reason.as_bytes()), Kind::Needed);
        }
    }

    fn disconnected(&self, peer: DeviceId) {
        self.to_viewer(
            peer,
            message(STOPPED, b"the device disconnected"),
            Kind::Needed,
        );
        if let Some(cast) = self.casts().get_mut(&peer) {
            let _ = writeln!(cast.stdin, "stop");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chosen_resolution_is_remembered_for_each_network() {
        assert_eq!(parse_resolution("resolution 1080"), Some(Some(1080)));
        assert_eq!(parse_resolution("resolution auto\n"), Some(None));
        for other in ["resolution 1081", "resolution", "resolution -1", "stop"] {
            assert_eq!(parse_resolution(other), None, "{other}");
        }
        let dir = tempfile::tempdir().expect("a folder");
        let file = dir.path().join("screen-resolution.json");
        let mut chosen = Resolutions::load(&file);
        assert_eq!(chosen, Resolutions::default(), "automatic at first");
        *chosen.on(true) = Some(480);
        chosen.save(&file);
        *chosen.on(false) = Some(1080);
        chosen.save(&file);
        let mut loaded = Resolutions::load(&file);
        assert_eq!(loaded, chosen);
        assert_eq!(*loaded.on(true), Some(480));
        // From a newer version, or edited by hand.
        std::fs::write(&file, r#"{"local":99,"internet":360,"other":1}"#).expect("written");
        let loaded = Resolutions::load(&file);
        assert_eq!((loaded.local, loaded.internet), (None, Some(360)));
    }

    #[test]
    fn viewer_lines_become_input() {
        assert_eq!(
            parse_input("tap 0.25 0.5"),
            Some(ScreenInput::Tap { x: 0.25, y: 0.5 })
        );
        assert_eq!(
            parse_input("swipe 300 0.5 0.8 0.5 0.6 0.5 0.2"),
            Some(ScreenInput::Swipe {
                points: vec![(0.5, 0.8), (0.5, 0.6), (0.5, 0.2)],
                duration_ms: 300
            })
        );
        assert_eq!(
            parse_input("key recents"),
            Some(ScreenInput::Key {
                key: ScreenKey::Recents
            })
        );
        assert_eq!(
            parse_input("text héllo wörld"),
            Some(ScreenInput::Text {
                text: "héllo wörld".into()
            })
        );
        assert_eq!(
            parse_input(r"paste one\ntwo \\n"),
            Some(ScreenInput::Text {
                text: "one\ntwo \\n".into()
            })
        );
        assert_eq!(
            parse_input("touch move 0.25 1"),
            Some(ScreenInput::Touch {
                action: TouchAction::Move,
                x: 0.25,
                y: 1.0
            })
        );
        assert_eq!(parse_input("touch poke 0.25 1"), None);
        assert_eq!(parse_input("touch up 0.25"), None);
        assert_eq!(
            parse_input("scroll 0.5 0.25 0 -1.5"),
            Some(ScreenInput::ScrollAt {
                x: 0.5,
                y: 0.25,
                dx: 0.0,
                dy: -1.5
            })
        );
        // A typed space is the text " ".
        assert_eq!(
            parse_input("text  "),
            Some(ScreenInput::Text { text: " ".into() })
        );
        assert_eq!(
            parse_input("move 0.1 0.9"),
            Some(ScreenInput::Pointer { x: 0.1, y: 0.9 })
        );
        assert_eq!(
            parse_input("button right press 0.5 0.25"),
            Some(ScreenInput::Button {
                x: 0.5,
                y: 0.25,
                button: MouseButton::Right,
                action: ButtonAction::Press
            })
        );
        assert_eq!(
            parse_input("wheel 0 -3"),
            Some(ScreenInput::Wheel { dx: 0.0, dy: -3.0 })
        );
        assert_eq!(
            parse_input("combo ctrl+shift key f5"),
            Some(ScreenInput::Combo {
                key: Some(SpecialKey::F(5)),
                text: None,
                modifiers: Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Modifiers::default()
                }
            })
        );
        // A typed space with Ctrl held.
        assert_eq!(
            parse_input("combo ctrl text  "),
            Some(ScreenInput::Combo {
                key: None,
                text: Some(" ".into()),
                modifiers: Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                }
            })
        );
        assert_eq!(
            parse_input("gesture 4 left"),
            Some(ScreenInput::Gesture {
                fingers: 4,
                direction: SwipeDirection::Left
            })
        );
        assert_eq!(parse_input("gesture 4 sideways"), None);
        assert_eq!(
            gesture_for("hyprland", SwipeDirection::Left),
            Some(GestureAction::Hyprland("e+1"))
        );
        assert_eq!(gesture_for("hyprland", SwipeDirection::Up), None);
        assert!(matches!(
            gesture_for("gnome", SwipeDirection::Right),
            Some(GestureAction::Keys(Some(SpecialKey::PageUp), m)) if m.logo
        ));
        assert_eq!(
            parse_input("combo super"),
            Some(ScreenInput::Combo {
                key: None,
                text: None,
                modifiers: Modifiers {
                    logo: true,
                    ..Modifiers::default()
                }
            })
        );
        assert_eq!(parse_input("combo hyper key f5"), None);
        assert_eq!(parse_input("combo - key f99"), None);
        assert_eq!(parse_input("button left wiggle 0.5 0.5"), None);
        assert_eq!(parse_input("tap 0.5"), None);
        assert_eq!(parse_input("stop"), None);
    }
}
