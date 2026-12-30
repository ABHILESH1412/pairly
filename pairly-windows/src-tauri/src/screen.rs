//! Screens, both ways, and the presentation laser pointer.
//!
//! **A phone's screen on this PC:** a window of its own (`screen.html`) asks the phone to share,
//! receives the phone's H.264 video over a channel (messages `[kind u8][payload]`: 1 started
//! `[width u32 BE][height u32 BE][live u8][resizable u8][resolution u16 BE]` (the last: the one
//! picked here, 0 for automatic), 2 frame `[flags u8][access unit]` with flag 1 key frame and
//! 2 codec setup, 3 stopped `[reason]`) and decodes it in the page (WebCodecs, on the GPU).
//! What you do in the window goes back to the phone: touches and scrolling as they happen if it
//! takes them (live), else as finished taps and swipes; keys, shortcuts and text. Closing the
//! window stops the phone's sharing. The resolution is picked in the window, and remembered:
//! one for local networks, one for the internet.
//!
//! **Another PC's screen** works the same way, but what you do goes over as the mouse (moves,
//! buttons, wheel) and keyboard (keys with their modifiers, so shortcuts work).
//!
//! **This PC's screen on a phone or another PC:** one asking starts a recording of the main
//! screen ([`crate::platform::capture`]), encoded to H.264 and sent to it; a phone's touches (or
//! a PC's mouse and keyboard) become clicks, drags, scrolling and typing here. A notification
//! shows while it lasts, with a button to stop it.
//!
//! **The laser pointer:** a phone holding its "Pointer" button moves a red dot over everything
//! on screen, drawn by a click-through, always-on-top window (`laser.html`) that closes after
//! a minute without pointing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use pairly_core::{DeviceId, PeerInfo};
use pairly_plugins::input::{
    ButtonAction, KeyInput, LaserAction, LaserPointer, Modifiers, MouseButton, PointerButton,
    SpecialKey,
};
use pairly_plugins::screen::{
    Quality, RESOLUTIONS, ScreenAction, ScreenAudio, ScreenFrame, ScreenInput, ScreenKey,
    ScreenStarted, TouchAction,
};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::backend::{Backend, lock};
use crate::platform::capture::{self, Recording};
use crate::platform::toast;
use crate::settings::Settings;

const STARTED: u8 = 1;
const FRAME: u8 = 2;
const STOPPED: u8 = 3;
/// `[rate u32][channels u8][16-bit samples]`: the other device's sound.
const AUDIO: u8 = 4;

/// Close the laser overlay this long after the pointer was last hidden.
const LASER_IDLE: Duration = Duration::from_secs(60);

struct Cast {
    recording: Recording,
    /// What this PC plays, along with the picture (stops when dropped).
    _sound: Option<crate::platform::loopback::Loopback>,
    /// A viewing PC's mouse buttons held down here (let go when the sharing ends).
    held: Vec<MouseButton>,
}

#[derive(Default)]
struct Laser {
    open: bool,
    hidden_since: Option<Instant>,
}

pub struct Screens {
    backend: Weak<Backend>,
    viewers: Mutex<HashMap<DeviceId, Channel<InvokeResponseBody>>>,
    casts: Mutex<HashMap<DeviceId, Cast>>,
    laser: Mutex<Laser>,
}

/// Windows' shortcut for a touchpad swipe: fingers left shows the next virtual desktop, right
/// the previous one, up all windows (Task View), down the desktop.
fn gesture_keys(direction: pairly_plugins::screen::SwipeDirection) -> KeyInput {
    use pairly_plugins::screen::SwipeDirection;
    let win = Modifiers {
        logo: true,
        ..Modifiers::default()
    };
    let win_ctrl = Modifiers { ctrl: true, ..win };
    let (key, text, modifiers) = match direction {
        SwipeDirection::Left => (Some(SpecialKey::Right), None, win_ctrl),
        SwipeDirection::Right => (Some(SpecialKey::Left), None, win_ctrl),
        SwipeDirection::Up => (Some(SpecialKey::Tab), None, win),
        SwipeDirection::Down => (None, Some("d".to_owned()), win),
    };
    KeyInput {
        text,
        key,
        modifiers,
    }
}

/// The resolution chosen for screens watched over the internet, or on a local network.
pub fn resolution(settings: &Settings, internet: bool) -> Option<u16> {
    let chosen = if internet {
        settings.screen_resolution_internet
    } else {
        settings.screen_resolution
    };
    chosen.filter(|r| RESOLUTIONS.contains(r))
}

pub fn label(peer: DeviceId) -> String {
    format!("screen-{peer}")
}

fn message(kind: u8, payload: &[u8]) -> InvokeResponseBody {
    let mut out = Vec::with_capacity(payload.len() + 1);
    out.push(kind);
    out.extend_from_slice(payload);
    InvokeResponseBody::Raw(out)
}

impl Screens {
    pub fn new(backend: Weak<Backend>) -> Arc<Self> {
        let this = Arc::new(Self {
            backend,
            viewers: Mutex::default(),
            casts: Mutex::default(),
            laser: Mutex::default(),
        });
        // Close the laser overlay once it's been idle a while.
        let weak = Arc::downgrade(&this);
        std::thread::Builder::new()
            .name("pairly-laser".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let Some(this) = weak.upgrade() else { return };
                    let idle = {
                        let l = lock(&this.laser);
                        l.open && l.hidden_since.is_some_and(|t| t.elapsed() > LASER_IDLE)
                    };
                    if idle {
                        this.close_laser();
                    }
                }
            })
            .ok();
        this
    }

    pub fn backend(&self) -> Weak<Backend> {
        self.backend.clone()
    }

    fn plugin(&self) -> Option<Arc<pairly_plugins::screen::ScreenPlugin>> {
        Some(self.backend.upgrade()?.features().ok()?.screen)
    }

    /// Devices this PC's screen is shown on.
    pub fn casting(&self) -> Vec<DeviceId> {
        lock(&self.casts).keys().copied().collect()
    }

    /// Everything stops (Pairly is switched off).
    pub fn stop_all(&self) {
        let viewers: Vec<DeviceId> = lock(&self.viewers).keys().copied().collect();
        for peer in viewers {
            self.viewer_stopped(peer, "Pairly was switched off");
        }
        let casts: Vec<DeviceId> = self.casting();
        for peer in casts {
            self.stop_cast(peer, None);
        }
    }

    // ----- a phone's screen here -----------------------------------------------------------

    /// Open (or bring up) the window showing a phone's screen (or another PC's, `pc`).
    pub fn open_viewer(&self, peer: DeviceId, name: &str, pc: bool) -> anyhow::Result<()> {
        let b = self
            .backend
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("Pairly is stopping"))?;
        if let Some(w) = b.app.get_webview_window(&label(peer)) {
            let _ = w.unminimize();
            let _ = w.set_focus();
            return Ok(());
        }
        let mut query = format!("screen.html?id={peer}&name={}", url_escape(name));
        let size = if pc {
            query.push_str("&pc=1");
            (1280.0, 800.0)
        } else {
            (420.0, 860.0)
        };
        WebviewWindowBuilder::new(&b.app, label(peer), WebviewUrl::App(query.into()))
            .title(format!("{name} · Pairly"))
            .inner_size(size.0, size.1)
            .min_inner_size(240.0, 240.0)
            .build()?;
        Ok(())
    }

    /// `adb`, to start the phone screen helper over USB debugging (see
    /// [`pairly_plugins::screen_helper`]): the Android SDK's if it's installed, else the one on
    /// the PATH. Never with a console window.
    pub fn adb_command() -> tokio::process::Command {
        let sdk = std::env::var_os("LOCALAPPDATA")
            .map(|d| std::path::PathBuf::from(d).join(r"Android\Sdk\platform-tools\adb.exe"))
            .filter(|p| p.exists());
        #[allow(unused_mut)] // creation flags exist only on Windows
        let mut cmd = tokio::process::Command::new(sdk.unwrap_or_else(|| "adb".into()));
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }

    /// The viewer window is ready for video: ask the phone to share.
    pub fn watch(
        &self,
        peer: DeviceId,
        channel: Channel<InvokeResponseBody>,
    ) -> anyhow::Result<()> {
        lock(&self.viewers).insert(peer, channel);
        let plugin = self
            .plugin()
            .ok_or_else(|| anyhow::anyhow!("Pairly is off"))?;
        if let Err(e) = plugin.request(peer, ScreenAction::Start) {
            lock(&self.viewers).remove(&peer);
            return Err(e.into());
        }
        Ok(())
    }

    /// The viewer window closed: the phone can stop sharing.
    pub fn viewer_closed(&self, peer: DeviceId) {
        // Windows gets its shortcuts back.
        crate::platform::keyhook::control(None);
        if lock(&self.viewers).remove(&peer).is_some()
            && let Some(plugin) = self.plugin()
        {
            let _ = plugin.request(peer, ScreenAction::Stop);
        }
    }

    pub fn viewer_input(&self, peer: DeviceId, input: ScreenInput) -> anyhow::Result<()> {
        let plugin = self
            .plugin()
            .ok_or_else(|| anyhow::anyhow!("Pairly is off"))?;
        Ok(plugin.input(peer, input)?)
    }

    /// The resolution was picked in `peer`'s viewer: remembered for links like this one, and
    /// the screens being watched change to it.
    pub fn choose_resolution(&self, peer: DeviceId, resolution: Option<u16>) -> anyhow::Result<()> {
        let (backend, plugin) = self
            .backend
            .upgrade()
            .zip(self.plugin())
            .ok_or_else(|| anyhow::anyhow!("Pairly is off"))?;
        let internet = plugin.over_internet(peer);
        tracing::info!(device = %peer, resolution, internet, "another screen resolution");
        backend.change_settings(|s| {
            if internet {
                s.screen_resolution_internet = resolution;
            } else {
                s.screen_resolution = resolution;
            }
        });
        plugin.resolution_changed();
        Ok(())
    }

    pub fn viewer_started(&self, peer: DeviceId, screen: ScreenStarted) {
        let internet = self.plugin().is_some_and(|p| p.over_internet(peer));
        let chosen = self
            .backend
            .upgrade()
            .filter(|_| screen.resizable)
            .and_then(|b| resolution(&b.settings(), internet))
            .unwrap_or(0);
        let mut payload = screen.width.to_be_bytes().to_vec();
        payload.extend_from_slice(&screen.height.to_be_bytes());
        payload.extend_from_slice(&[u8::from(screen.live), u8::from(screen.resizable)]);
        payload.extend_from_slice(&chosen.to_be_bytes());
        self.to_viewer(peer, message(STARTED, &payload));
    }

    pub fn viewer_frame(&self, peer: DeviceId, frame: &ScreenFrame) {
        let flags = u8::from(frame.key) | (u8::from(frame.config) << 1);
        let mut out = Vec::with_capacity(frame.data.len() + 2);
        out.push(FRAME);
        out.push(flags);
        out.extend_from_slice(&frame.data);
        self.to_viewer(peer, InvokeResponseBody::Raw(out));
    }

    pub fn viewer_audio(&self, peer: DeviceId, audio: &ScreenAudio) {
        let mut out = Vec::with_capacity(audio.data.len() + 6);
        out.push(AUDIO);
        out.extend_from_slice(&audio.rate.to_be_bytes());
        out.push(audio.channels);
        out.extend_from_slice(&audio.data);
        self.to_viewer(peer, InvokeResponseBody::Raw(out));
    }

    /// The sharing ended. The window stays, and can ask again.
    pub fn viewer_stopped(&self, peer: DeviceId, reason: &str) {
        // Taken out first: sending mustn't hold the lock.
        let channel = lock(&self.viewers).remove(&peer);
        if let Some(channel) = channel {
            let _ = channel.send(message(STOPPED, reason.as_bytes()));
        }
    }

    fn to_viewer(&self, peer: DeviceId, msg: InvokeResponseBody) {
        let channel = lock(&self.viewers).get(&peer).cloned();
        if let Some(channel) = channel
            && channel.send(msg).is_err()
        {
            // The window is gone.
            self.viewer_closed(peer);
        }
    }

    // ----- this PC's screen on a phone -----------------------------------------------------

    /// A device asks to see this screen: start recording, or change the recording it watches.
    pub fn start_cast(&self, from: &PeerInfo, quality: Quality) -> Result<(), String> {
        if let Some(cast) = lock(&self.casts).get(&from.id) {
            tracing::info!(device = %from.id, ?quality, "changing the shared screen's video");
            cast.recording.change(quality);
            return Ok(());
        }
        if crate::locked::locked() && crate::locked::access() != "on" {
            return Err(crate::locked::NOT_SET_UP.into());
        }
        let weak = self.backend.clone();
        let peer = from.clone();
        let on_stop = Arc::new(AtomicBool::new(false));
        tracing::info!(device = %from.id, ?quality, "sharing this PC's screen");
        let wanted = Arc::new(capture::Wanted::new(quality));
        let recording = capture::start(
            wanted.clone(),
            Box::new({
                let weak = weak.clone();
                let peer = peer.clone();
                move |event| {
                    let Some(b) = weak.upgrade() else {
                        return false;
                    };
                    let Some(plugin) = b.screens.plugin() else {
                        return false;
                    };
                    match event {
                        capture::Event::Started { width, height } => {
                            let screen = ScreenStarted {
                                width,
                                height,
                                live: false,
                                resizable: true,
                            };
                            if let Err(e) = plugin.started(peer.id, screen) {
                                tracing::warn!(error = %e, "can't start sharing the screen");
                                return false;
                            }
                            true
                        }
                        capture::Event::Frame { data, key } => {
                            let frame = ScreenFrame {
                                data,
                                key,
                                config: false,
                            };
                            let feedback = plugin.frame(peer.id, &frame).unwrap_or_default();
                            if let Some(kbit) = feedback.kbit {
                                wanted.set_bitrate(kbit);
                            }
                            feedback.key_frame
                        }
                        capture::Event::Stopped(reason) => {
                            if !on_stop.swap(true, Ordering::SeqCst) {
                                b.screens.stop_cast(peer.id, Some(&reason));
                            }
                            false
                        }
                    }
                }
            }),
        )
        .map_err(|e| format!("can't record the screen: {e}"))?;
        let sound = crate::platform::loopback::start(Box::new({
            let (weak, id) = (weak.clone(), from.id);
            move |rate, channels, data| {
                if let Some(plugin) = weak.upgrade().and_then(|b| b.screens.plugin()) {
                    let _ = plugin.audio(
                        id,
                        &ScreenAudio {
                            rate,
                            channels,
                            data,
                        },
                    );
                }
            }
        }));
        lock(&self.casts).insert(
            from.id,
            Cast {
                recording,
                _sound: sound,
                held: Vec::new(),
            },
        );
        tracing::info!(device = %from.id, "sharing this PC's screen");
        // "Your screen is being shared", with a way to stop it.
        if let Some(b) = weak.upgrade() {
            let (weak, id) = (self.backend.clone(), from.id);
            toast::show(
                &toast::Toast {
                    title: format!("Sharing your screen with {}", from.name),
                    body: "It can see your screen and control the mouse and keyboard".into(),
                    buttons: vec![toast::Button {
                        id: "stop".into(),
                        label: "Stop Sharing".into(),
                    }],
                    silent: true,
                    tag: "cast".into(),
                    group: from.id.to_string(),
                    ..toast::Toast::default()
                },
                Some(Box::new(move |event| {
                    if let (toast::ToastEvent::Clicked(_), Some(b)) = (event, weak.upgrade()) {
                        b.screens.stop_cast(id, Some("stopped on the PC"));
                    }
                })),
            );
            b.emit();
        }
        Ok(())
    }

    /// Stop sharing this screen with a phone (telling it why, if `reason`).
    pub fn stop_cast(&self, peer: DeviceId, reason: Option<&str>) {
        let Some(cast) = lock(&self.casts).remove(&peer) else {
            return;
        };
        cast.recording.stop();
        if let Some(b) = self.backend.upgrade() {
            for button in cast.held {
                b.input.button(PointerButton {
                    button,
                    action: ButtonAction::Release,
                });
            }
        }
        tracing::info!(device = %peer, reason, "stopped sharing this PC's screen");
        if let (Some(reason), Some(plugin)) = (reason, self.plugin()) {
            let _ = plugin.stopped(peer, reason);
        }
        toast::remove(&peer.to_string(), "cast");
        if let Some(b) = self.backend.upgrade() {
            b.emit();
        }
    }

    /// The viewer's touches and keys (a phone) or mouse and keyboard (a PC), as this PC's
    /// pointer and keyboard.
    pub fn cast_input(&self, from: &PeerInfo, input: ScreenInput) {
        let Some(b) = self.backend.upgrade() else {
            return;
        };
        // Where the shared monitor is on the desktop: (x, y, width, height) in pixels.
        let monitor = lock(&self.casts)
            .get(&from.id)
            .map(|c| c.recording.monitor());
        let Some(monitor) = monitor else {
            return;
        };
        let pc = &b.input;
        let at = |x: f32, y: f32| {
            (
                monitor.0 + (x * monitor.2 as f32) as i32,
                monitor.1 + (y * monitor.3 as f32) as i32,
            )
        };
        let click = |button| {
            pc.button(PointerButton {
                button,
                action: ButtonAction::Click,
            });
        };
        match input {
            ScreenInput::Tap { x, y } => {
                pc.move_to(at(x, y));
                click(MouseButton::Left);
            }
            ScreenInput::LongPress { x, y } => {
                pc.move_to(at(x, y));
                click(MouseButton::Right);
            }
            ScreenInput::Swipe {
                points,
                duration_ms,
            } => {
                // Hold the button while moving through the points, at the swipe's pace.
                let step =
                    Duration::from_millis(u64::from(duration_ms) / points.len().max(1) as u64)
                        .min(Duration::from_millis(40));
                let points: Vec<(i32, i32)> = points.into_iter().map(|(x, y)| at(x, y)).collect();
                pc.drag(points, step);
            }
            // Two fingers: the content follows them (as on a touch screen).
            ScreenInput::Scroll { dx, dy } => {
                // About 40 pixels a wheel step.
                let px = monitor.3 as f32 / 40.0;
                pc.pointer(pairly_plugins::input::PointerMotion {
                    dx: 0.0,
                    dy: 0.0,
                    scroll_x: -dx * px,
                    scroll_y: -dy * px,
                });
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
                pc.key(KeyInput {
                    text: None,
                    key: Some(special),
                    modifiers: Modifiers::default(),
                });
            }
            ScreenInput::Text { text } => pc.key(KeyInput {
                text: Some(text),
                key: None,
                modifiers: Modifiers::default(),
            }),
            // Another PC's mouse and keyboard.
            ScreenInput::Pointer { x, y } => pc.move_to(at(x, y)),
            ScreenInput::Button {
                x,
                y,
                button,
                action,
            } => {
                if let Some(cast) = lock(&self.casts).get_mut(&from.id) {
                    cast.held.retain(|b| *b != button);
                    if action == ButtonAction::Press {
                        cast.held.push(button);
                    }
                }
                pc.move_to(at(x, y));
                pc.button(PointerButton { button, action });
            }
            // A finger as it moves: the left button (this PC doesn't ask for these).
            ScreenInput::Touch { action, x, y } => self.cast_input(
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
                pc.move_to(at(x, y));
                self.cast_input(from, ScreenInput::Wheel { dx, dy });
            }
            ScreenInput::Wheel { dx, dy } => pc.pointer(pairly_plugins::input::PointerMotion {
                dx: 0.0,
                dy: 0.0,
                scroll_x: dx,
                scroll_y: dy,
            }),
            ScreenInput::Combo {
                key,
                text,
                modifiers,
            } => pc.key(KeyInput {
                text,
                key,
                modifiers,
            }),
            // A swipe made on the viewer's touchpad: what Windows does for it here.
            ScreenInput::Gesture { direction, .. } => pc.key(gesture_keys(direction)),
        }
    }

    // ----- the laser pointer ---------------------------------------------------------------

    pub fn laser(&self, laser: LaserPointer) {
        let Some(b) = self.backend.upgrade() else {
            return;
        };
        if laser.action == LaserAction::Show {
            let mut l = lock(&self.laser);
            l.hidden_since = None;
            let exists = b.app.get_webview_window("laser").is_some();
            if !exists {
                drop(l);
                if let Err(e) = open_laser(&b.app) {
                    tracing::warn!(error = %e, "can't show the laser pointer");
                    return;
                }
                l = lock(&self.laser);
            }
            l.open = true;
        } else if laser.action == LaserAction::Hide {
            lock(&self.laser).hidden_since = Some(Instant::now());
        }
        let action = match laser.action {
            LaserAction::Show => "show",
            LaserAction::Move => "move",
            LaserAction::Hide => "hide",
        };
        let _ = b
            .app
            .emit_to("laser", "laser", (action, laser.dx, laser.dy));
    }

    fn close_laser(&self) {
        let mut l = lock(&self.laser);
        l.open = false;
        l.hidden_since = None;
        if let Some(w) = self
            .backend
            .upgrade()
            .and_then(|b| b.app.get_webview_window("laser"))
        {
            let _ = w.close();
        }
    }
}

/// The laser overlay: transparent, on top of everything (full-screen slides too), covering the
/// main screen, and letting clicks through.
fn open_laser(app: &tauri::AppHandle) -> anyhow::Result<()> {
    let monitor = app
        .primary_monitor()?
        .ok_or_else(|| anyhow::anyhow!("no screen"))?;
    let window = WebviewWindowBuilder::new(app, "laser", WebviewUrl::App("laser.html?on".into()))
        .title("Pairly pointer")
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .visible(false)
        .build()?;
    window.set_position(*monitor.position())?;
    window.set_size(*monitor.size())?;
    window.set_ignore_cursor_events(true)?;
    window.show()?;
    Ok(())
}

fn url_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use pairly_plugins::input::{ButtonAction, Modifiers, MouseButton, SpecialKey};
    use pairly_plugins::screen::ScreenInput;

    /// What `screen.js` sends for another PC's screen reads as the right input.
    #[test]
    fn the_viewers_pc_input_reads() {
        let read = |json: &str| serde_json::from_str::<ScreenInput>(json).unwrap();
        assert_eq!(
            read(r#"{"kind":"pointer","x":0.25,"y":0.5}"#),
            ScreenInput::Pointer { x: 0.25, y: 0.5 }
        );
        assert_eq!(
            read(r#"{"kind":"button","x":0.1,"y":0.2,"button":"right","action":"press"}"#),
            ScreenInput::Button {
                x: 0.1,
                y: 0.2,
                button: MouseButton::Right,
                action: ButtonAction::Press,
            }
        );
        assert_eq!(
            read(r#"{"kind":"wheel","dx":0,"dy":-1.5}"#),
            ScreenInput::Wheel { dx: 0.0, dy: -1.5 }
        );
        let mods = |ctrl, alt, shift, logo| Modifiers {
            ctrl,
            alt,
            shift,
            logo,
        };
        assert_eq!(
            read(
                r#"{"kind":"combo","key":{"f":5},"modifiers":{"ctrl":false,"alt":true,"shift":false,"super":false}}"#
            ),
            ScreenInput::Combo {
                key: Some(SpecialKey::F(5)),
                text: None,
                modifiers: mods(false, true, false, false),
            }
        );
        assert_eq!(
            read(
                r#"{"kind":"combo","key":"page_down","modifiers":{"ctrl":true,"alt":false,"shift":true,"super":false}}"#
            ),
            ScreenInput::Combo {
                key: Some(SpecialKey::PageDown),
                text: None,
                modifiers: mods(true, false, true, false),
            }
        );
        assert_eq!(
            read(
                r#"{"kind":"combo","text":"c","modifiers":{"ctrl":true,"alt":false,"shift":false,"super":false}}"#
            ),
            ScreenInput::Combo {
                key: None,
                text: Some("c".into()),
                modifiers: mods(true, false, false, false),
            }
        );
        // The Windows key alone.
        assert_eq!(
            read(
                r#"{"kind":"combo","modifiers":{"ctrl":false,"alt":false,"shift":false,"super":true}}"#
            ),
            ScreenInput::Combo {
                key: None,
                text: None,
                modifiers: mods(false, false, false, true),
            }
        );
    }
}
