//! `pairly-gtk --screen <name> [--pc]`: shows a phone's (or, with `--pc`, another PC's) screen
//! and controls it.
//!
//! pairlyd starts this when you ask to see a device's screen. It writes the stream on stdin as
//! messages `[kind u8][length u32 BE][payload]`:
//! - 1 started: `[width u32][height u32][live u8][resizable u8][resolution u16]` (live 1: a
//!   phone that takes touches as they happen; resizable 1: the device follows the resolution
//!   picked here, which is the last number, 0 for automatic); again after the phone turns, the
//!   resolution changes, or a stopped sharing starts over;
//! - 2 frame: `[flags u8][H.264 access unit]` (flag 1: key frame);
//! - 3 stopped: the reason, UTF-8;
//! - 4 sound: `[rate u32][channels u8][16-bit samples]`, played as it comes.
//!
//! What you do in the window goes back on stdout, one line each (positions are fractions of
//! the video). A live phone gets the finger as it moves: `touch down|move|up|cancel x y`,
//! `scroll x y dx dy` (in wheel steps) and shortcuts as `combo …`; others get finished gestures:
//! `tap x y`, `long x y`, `swipe <ms> x1 y1 x2 y2 …`. Both get `key back|home|recents|enter|…`,
//! `text <text>` and `paste <text>` (`\n` for a line break, `\\` for a backslash). A PC gets the
//! mouse and keyboard:
//! `move x y`, `button left|right|middle press|release x y`, `wheel dx dy`,
//! `combo <ctrl+alt+shift+super or -> [key <name>|text <text>]` and, in Control mode,
//! `gesture <fingers> left|right|up|down`. `resolution auto|1080|720|480|360` picks another
//! one, `start` asks to share again after it stopped, and `stop` ends it. Closing the window
//! ends the stream.
//!
//! Control mode (another PC): this desktop's own shortcuts and touchpad gestures (Super+E,
//! Alt+Tab, a 4-finger swipe…) go to the other PC too. It's on while the toggle is, or while
//! the window is full screen, and only while the window has focus; Ctrl+Alt pressed and
//! released on their own turns it off.
//!
//! Video is decoded by GStreamer (hardware decoding when the GPU has it) into a GTK picture.

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::Instant;

use gstreamer::prelude::*;
use relm4::adw::prelude::*;
use relm4::{adw, gtk};

/// Pressing longer than this without moving is a long-press.
const LONG_PRESS_MS: u128 = 500;
/// Moving less than this (pixels) is still a tap.
const TAP_SLOP: f64 = 8.0;
/// Most points kept for one swipe: twice as many are thinned to every other one.
const MAX_POINTS: usize = 120;
/// Touchpads scroll in pixels, wheels in steps: this many pixels are about one step.
const PIXELS_PER_STEP: f64 = 20.0;
/// The longest text in one message (bytes), and how much of the clipboard is pasted.
const PASTE_PIECE: usize = 900;
const PASTE_MAX: usize = 50_000;
/// No picture this long after asking: say what might be wrong.
const SLOW_START: std::time::Duration = std::time::Duration::from_secs(12);
/// A touchpad swipe shorter than this (pixels) isn't a gesture.
const SWIPE_DISTANCE: f64 = 80.0;

/// Control mode: every shortcut and gesture goes to the other PC.
struct Control {
    on: Cell<bool>,
    window: adw::Window,
    toggle: gtk::ToggleButton,
    banner: adw::Banner,
}

impl Control {
    fn set(&self, on: bool) {
        if self.on.replace(on) == on {
            return;
        }
        self.toggle.set_active(on);
        self.banner.set_revealed(on);
        // Asks the desktop to pass its own shortcuts (and, on Hyprland, its gestures) to
        // this window while it has focus.
        if let Some(toplevel) = self.window.surface().and_downcast::<gtk::gdk::Toplevel>() {
            if on {
                toplevel.inhibit_system_shortcuts(None::<&gtk::gdk::Event>);
            } else {
                toplevel.restore_system_shortcuts();
            }
        }
        if !on && self.window.is_fullscreen() {
            self.window.unfullscreen();
        }
    }
}

/// The stream starts, or goes on differently.
struct Started {
    width: u32,
    height: u32,
    /// The phone takes touches live.
    live: bool,
    /// The device follows the resolution picked here (an older Pairly doesn't).
    resizable: bool,
    /// The one picked (0: automatic).
    resolution: u16,
}

impl Started {
    fn read(body: &[u8]) -> Option<Self> {
        let number = |at: usize| {
            body.get(at..at + 4)?
                .try_into()
                .ok()
                .map(u32::from_be_bytes)
        };
        Some(Self {
            width: number(0)?,
            height: number(4)?,
            live: body.get(8) == Some(&1),
            resizable: body.get(9) == Some(&1),
            resolution: body
                .get(10..12)
                .map_or(0, |b| u16::from_be_bytes([b[0], b[1]])),
        })
    }
}

enum Msg {
    Started(Started),
    Stopped(String),
}

/// The menu that picks the picture's resolution.
#[derive(Clone)]
struct ResolutionMenu {
    button: gtk::MenuButton,
    /// The one picked, by name.
    picked: gtk::gio::SimpleAction,
    /// The other device's name.
    device: String,
}

/// Its choices: what they're called to pairlyd, on the button and in the menu. The names are
/// the picture's shorter side in pixels.
const RESOLUTIONS: [(&str, &str, &str); 5] = [
    ("auto", "Auto", "Automatic"),
    ("1080", "1080p", "1080p (sharpest)"),
    ("720", "720p", "720p"),
    ("480", "480p", "480p"),
    ("360", "360p", "360p (least data)"),
];

impl ResolutionMenu {
    fn new(window: &adw::Window, device: &str) -> Self {
        let menu = gtk::gio::Menu::new();
        for (name, _, label) in RESOLUTIONS {
            menu.append(Some(label), Some(&format!("screen.resolution::{name}")));
        }
        let button = gtk::MenuButton::builder()
            .label("Auto")
            .menu_model(&menu)
            .focusable(false)
            .focus_on_click(false)
            .sensitive(false)
            .tooltip_text("Resolution")
            .build();
        let picked = gtk::gio::SimpleAction::new_stateful(
            "resolution",
            Some(gtk::glib::VariantTy::STRING),
            &"auto".to_variant(),
        );
        picked.connect_activate({
            let button = button.clone();
            move |action, name| {
                let Some(name) = name.and_then(gtk::glib::Variant::str) else {
                    return;
                };
                if action.state().as_ref().and_then(gtk::glib::Variant::str) != Some(name) {
                    show_picked(action, &button, name);
                    emit(&format!("resolution {name}"));
                }
            }
        });
        let actions = gtk::gio::SimpleActionGroup::new();
        actions.add_action(&picked);
        window.insert_action_group("screen", Some(&actions));
        Self {
            button,
            picked,
            device: device.to_owned(),
        }
    }

    /// What the stream is like now.
    fn started(&self, screen: &Started) {
        let name = match screen.resolution {
            0 => "auto".to_owned(),
            r => r.to_string(),
        };
        show_picked(&self.picked, &self.button, &name);
        self.button.set_sensitive(screen.resizable);
        let (width, height) = (screen.width, screen.height);
        self.button.set_tooltip_text(Some(&if screen.resizable {
            format!("Resolution (now {width}×{height})")
        } else {
            let device = &self.device;
            format!("Update Pairly on {device} to choose the resolution (now {width}×{height})")
        }));
    }

    /// Whether it's open: the keyboard is the menu's then.
    fn is_open(&self) -> bool {
        self.button.is_active()
    }
}

fn show_picked(picked: &gtk::gio::SimpleAction, button: &gtk::MenuButton, name: &str) {
    let short = RESOLUTIONS.iter().find(|(n, ..)| *n == name);
    button.set_label(short.map_or("Auto", |(_, short, _)| short));
    picked.set_state(&name.to_variant());
}

/// One line to pairlyd. A closed stdout means pairlyd is gone; quit then.
fn emit(line: &str) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

pub fn run(title: &str, pc: bool) {
    if let Err(e) = gtk::init() {
        eprintln!("pairly-gtk --screen: can't open the display: {e}");
        std::process::exit(1);
    }
    let _ = adw::init();
    if let Err(e) = gstreamer::init() {
        eprintln!("pairly-gtk --screen: GStreamer: {e}");
        std::process::exit(1);
    }
    let pipeline = match gstreamer::parse::launch(
        "appsrc name=src is-live=true format=time do-timestamp=true \
           caps=video/x-h264,stream-format=byte-stream,alignment=au \
         ! h264parse ! decodebin3 ! videoconvert ! gtk4paintablesink name=sink sync=false",
    ) {
        Ok(p) => p.downcast::<gstreamer::Pipeline>().expect("a pipeline"),
        Err(e) => {
            eprintln!(
                "pairly-gtk --screen: no video decoder ({e}); install gst-plugin-gtk4 and gst-libav"
            );
            std::process::exit(1);
        }
    };
    let src = pipeline
        .by_name("src")
        .and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok())
        .expect("appsrc");
    let paintable: gtk::gdk::Paintable = pipeline
        .by_name("sink")
        .expect("sink")
        .property("paintable");

    let picture = gtk::Picture::builder()
        .paintable(&paintable)
        .content_fit(gtk::ContentFit::Contain)
        .hexpand(true)
        .vexpand(true)
        .build();
    let waiting = if pc {
        "Waiting for the PC… it may ask which screen to share."
    } else {
        "Connecting to the phone…"
    };
    let status = gtk::Label::builder()
        .label(waiting)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .css_classes(["title-3"])
        .margin_start(24)
        .margin_end(24)
        .build();
    let again = gtk::Button::builder()
        .label("Try Again")
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .visible(false)
        .build();
    let message = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .valign(gtk::Align::Center)
        .build();
    message.append(&status);
    message.append(&again);
    let stack = gtk::Stack::new();
    stack.add_named(&message, Some("status"));
    stack.add_named(&picture, Some("video"));

    let header = adw::HeaderBar::new();
    let window_title = adw::WindowTitle::new(title, if pc { "PC screen" } else { "Phone screen" });
    header.set_title_widget(Some(&window_title));
    // Keys this desktop keeps for itself (the Super key, Alt+Tab) as buttons.
    let buttons: &[(&str, &str, &str)] = if pc {
        &[
            (
                "view-app-grid-symbolic",
                "Start Menu (Super key)",
                "combo super",
            ),
            (
                "focus-windows-symbolic",
                "Switch Windows (Alt+Tab)",
                "combo alt key tab",
            ),
        ]
    } else {
        &[
            ("go-previous-symbolic", "Back", "key back"),
            ("go-home-symbolic", "Home", "key home"),
            ("view-app-grid-symbolic", "Recent Apps", "key recents"),
        ]
    };
    for &(icon, tip, line) in buttons {
        // Never keyboard-focused: Space and Enter are for typing on the other device, not for
        // pressing these.
        let button = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .focusable(false)
            .focus_on_click(false)
            .build();
        button.connect_clicked(move |_| emit(line));
        header.pack_start(&button);
    }
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    // Control mode and full screen (another PC only), and the resolution.
    let control_toggle = gtk::ToggleButton::builder()
        .icon_name("input-keyboard-symbolic")
        .tooltip_text(
            "Control Mode: every shortcut and gesture goes to this PC (Ctrl+Alt to release)",
        )
        .focusable(false)
        .focus_on_click(false)
        .build();
    let fullscreen = gtk::Button::builder()
        .icon_name("view-fullscreen-symbolic")
        .tooltip_text("Full Screen (Control Mode on)")
        .focusable(false)
        .focus_on_click(false)
        .build();
    let banner = adw::Banner::builder()
        .title(format!(
            "Controlling {title}: every shortcut and gesture goes there. Ctrl+Alt gives them back."
        ))
        .button_label("Release")
        .revealed(false)
        .build();
    if pc {
        header.pack_end(&fullscreen);
        header.pack_end(&control_toggle);
        view.add_top_bar(&banner);
    }
    view.set_content(Some(&stack));
    // As tall as a phone looks right, but within the monitor.
    let tallest = gtk::gdk::Display::default()
        .and_then(|d| d.monitors().item(0))
        .and_downcast::<gtk::gdk::Monitor>()
        .map_or(880, |m| (m.geometry().height() - 100).clamp(480, 880));
    let (width, height) = if pc {
        (1280, 800.min(tallest))
    } else {
        (420, tallest)
    };
    let window = adw::Window::builder()
        .title(format!(
            "{title} – {} Screen",
            if pc { "PC" } else { "Phone" }
        ))
        .default_width(width)
        .default_height(height)
        .content(&view)
        .build();
    let resolution = ResolutionMenu::new(&window, title);
    header.pack_end(&resolution.button);

    // The video's size, for mapping the pointer onto it.
    let video = Rc::new(Cell::new((0_u32, 0_u32)));
    let live = Rc::new(Cell::new(false));
    if pc {
        let control = Rc::new(Control {
            on: Cell::new(false),
            window: window.clone(),
            toggle: control_toggle.clone(),
            banner: banner.clone(),
        });
        control_toggle.connect_toggled({
            let control = control.clone();
            move |t| control.set(t.is_active())
        });
        banner.connect_button_clicked({
            let control = control.clone();
            move |_| control.set(false)
        });
        fullscreen.connect_clicked({
            let window = window.clone();
            move |_| window.fullscreen()
        });
        // Full screen means working on the other PC: Control mode with it.
        window.connect_fullscreened_notify({
            let control = control.clone();
            move |w| control.set(w.is_fullscreen())
        });
        connect_pc_input(&picture, &window, &video, &control, &resolution);
    } else {
        connect_input(&picture, &window, &video, &live, &resolution);
    }

    let main_loop = gtk::glib::MainLoop::new(None, false);
    window.connect_close_request({
        let main_loop = main_loop.clone();
        move |_| {
            emit("stop");
            main_loop.quit();
            gtk::glib::Propagation::Proceed
        }
    });

    // The stream arrives on stdin: frames go straight to the decoder from the reader thread;
    // the rest is for the window.
    let (tx, rx) = relm4::channel::<Msg>();
    std::thread::spawn({
        let src = src.clone();
        move || read_stream(&src, &tx)
    });
    // Which wait the "taking long" hint belongs to (0: not waiting).
    let waiting_since = Rc::new(Cell::new(0_u32));
    let hint_when_slow = {
        let (waiting_since, status) = (waiting_since.clone(), status.clone());
        move |wait: u32| {
            waiting_since.set(wait);
            let (waiting_since, status) = (waiting_since.clone(), status.clone());
            gtk::glib::timeout_add_local_once(SLOW_START, move || {
                if waiting_since.get() == wait {
                    status.set_label(if pc {
                        "Still waiting… the PC may be asking which screen to share."
                    } else {
                        "Still waiting… unlock the phone: it may be asking to share its screen."
                    });
                }
            });
        }
    };
    hint_when_slow(1);
    again.connect_clicked({
        let (status, hint_when_slow, window_title) =
            (status.clone(), hint_when_slow.clone(), window_title.clone());
        let waits = Cell::new(1_u32);
        move |button| {
            waits.set(waits.get() + 1);
            button.set_visible(false);
            status.set_label(waiting);
            window_title.set_subtitle(if pc { "PC screen" } else { "Phone screen" });
            hint_when_slow(waits.get());
            emit("start");
        }
    });

    gtk::glib::spawn_future_local({
        let (video, window, live) = (video.clone(), window.clone(), live.clone());
        async move {
            while let Some(msg) = rx.recv().await {
                match msg {
                    Msg::Started(screen) => {
                        waiting_since.set(0);
                        resolution.started(&screen);
                        let (w, h) = (screen.width, screen.height);
                        let (old_w, old_h) = video.replace((w, h));
                        live.set(screen.live);
                        // Shaped like the screen, at first and when it turns; otherwise the
                        // window stays as big as it was made.
                        let reshape = old_w == 0 || (old_w > old_h) != (w > h);
                        stack.set_visible_child_name("video");
                        // Shortcuts go there from the start; once released, they stay released.
                        if pc && old_w == 0 {
                            control_toggle.set_active(true);
                        }
                        window_title.set_subtitle(if pc {
                            "Use the mouse and keyboard to control it"
                        } else {
                            "Click, drag and scroll to control it"
                        });
                        if !reshape {
                            continue;
                        }
                        if pc && w > 0 {
                            let height = i32::try_from(u64::from(h) * 1280 / u64::from(w))
                                .unwrap_or(800)
                                .min(900);
                            window.set_default_size(1280, height.max(300));
                        } else if h > 0 {
                            // Its long side stays the same, upright or on its side.
                            let long = f64::from(tallest);
                            let scale = long / f64::from(w.max(h));
                            let width = (f64::from(w) * scale) as i32;
                            let height = (f64::from(h) * scale) as i32;
                            window.set_default_size(width.max(280), height.max(280));
                        }
                    }
                    Msg::Stopped(reason) => {
                        status.set_label(&format!("Screen sharing ended: {reason}"));
                        stack.set_visible_child_name("status");
                        window_title.set_subtitle("Stopped");
                        waiting_since.set(0);
                        again.set_visible(true);
                    }
                }
            }
        }
    });

    if pipeline.set_state(gstreamer::State::Playing).is_err() {
        eprintln!("pairly-gtk --screen: the video pipeline didn't start");
    }
    window.present();
    main_loop.run();
    let _ = pipeline.set_state(gstreamer::State::Null);
}

/// Read pairlyd's messages from stdin until it closes.
fn read_stream(src: &gstreamer_app::AppSrc, tx: &relm4::Sender<Msg>) {
    let mut stdin = std::io::stdin().lock();
    let mut head = [0_u8; 5];
    let mut sound: Option<Sound> = None;
    while stdin.read_exact(&mut head).is_ok() {
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > 4 * 1024 * 1024 {
            break;
        }
        let mut body = vec![0_u8; len];
        if stdin.read_exact(&mut body).is_err() {
            break;
        }
        match head[0] {
            1 => {
                if let Some(screen) = Started::read(&body) {
                    tx.send(Msg::Started(screen)).ok();
                }
            }
            2 if !body.is_empty() => {
                let mut buffer = gstreamer::Buffer::from_mut_slice(body.split_off(1));
                if body[0] & 1 == 0
                    && let Some(b) = buffer.get_mut()
                {
                    b.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
                }
                if src.push_buffer(buffer).is_err() {
                    break;
                }
            }
            3 => {
                tx.send(Msg::Stopped(String::from_utf8_lossy(&body).into_owned()))
                    .ok();
            }
            4 if body.len() > 5 => {
                let rate = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let channels = body[4];
                if sound
                    .as_ref()
                    .is_none_or(|s| (s.rate, s.channels) != (rate, channels))
                {
                    // (On a slower link it comes with fewer samples.)
                    sound = Sound::new(rate, channels);
                }
                if let Some(s) = &sound {
                    let _ = s
                        .src
                        .push_buffer(gstreamer::Buffer::from_mut_slice(body.split_off(5)));
                }
            }
            _ => {}
        }
    }
    let _ = src.end_of_stream();
    tx.send(Msg::Stopped("the connection closed".into())).ok();
}

/// The shared device's sound, played as it arrives: a short queue that drops the oldest when
/// it falls behind, so the sound stays with the picture.
struct Sound {
    rate: u32,
    channels: u8,
    src: gstreamer_app::AppSrc,
    pipeline: gstreamer::Pipeline,
}

impl Sound {
    fn new(rate: u32, channels: u8) -> Option<Self> {
        let description = format!(
            "appsrc name=sound is-live=true format=time do-timestamp=true \
               caps=audio/x-raw,format=S16LE,layout=interleaved,rate={rate},channels={channels} \
             ! queue max-size-time=200000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream \
             ! audioconvert ! audioresample ! autoaudiosink sync=false"
        );
        let pipeline = gstreamer::parse::launch(&description)
            .ok()?
            .downcast::<gstreamer::Pipeline>()
            .ok()?;
        let src = pipeline
            .by_name("sound")?
            .downcast::<gstreamer_app::AppSrc>()
            .ok()?;
        pipeline.set_state(gstreamer::State::Playing).ok()?;
        Some(Self {
            rate,
            channels,
            src,
            pipeline,
        })
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

/// Where `(x, y)` in the picture falls on the video, as fractions (beyond 0–1 outside it);
/// `None` before the video starts.
fn video_point(picture: &gtk::Picture, video: (u32, u32), x: f64, y: f64) -> Option<(f64, f64)> {
    let (vw, vh) = (f64::from(video.0), f64::from(video.1));
    let (w, h) = (f64::from(picture.width()), f64::from(picture.height()));
    if vw <= 0.0 || vh <= 0.0 || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / vw).min(h / vh);
    let (dw, dh) = (vw * scale, vh * scale);
    let (ox, oy) = ((w - dw) / 2.0, (h - dh) / 2.0);
    Some(((x - ox) / dw, (y - oy) / dh))
}

/// Where `(x, y)` in the picture falls on the video, as fractions; `None` outside it.
fn to_video(picture: &gtk::Picture, video: (u32, u32), x: f64, y: f64) -> Option<(f64, f64)> {
    video_point(picture, video, x, y)
        .filter(|(fx, fy)| (0.0..=1.0).contains(fx) && (0.0..=1.0).contains(fy))
}

/// A press in progress: when it started, the points (on the video) it went through, and where
/// it began in the picture.
type Stroke = (Instant, Vec<(f64, f64)>, (f64, f64));

/// A scroll event in wheel steps (touchpads report pixels).
fn wheel_steps(scroll: &gtk::EventControllerScroll, delta: f64) -> f64 {
    if scroll.unit() == gtk::gdk::ScrollUnit::Surface {
        delta / PIXELS_PER_STEP
    } else {
        delta
    }
}

/// Mouse and keyboard in the window, on the phone: the finger as it moves if the phone takes
/// that (`live`), else finished taps and swipes; scrolling, keys, shortcuts and text.
fn connect_input(
    picture: &gtk::Picture,
    window: &adw::Window,
    video: &Rc<Cell<(u32, u32)>>,
    live: &Rc<Cell<bool>>,
    menu: &ResolutionMenu,
) {
    connect_finger(picture, video, live);

    // Right click: Back, as on many phones' mice.
    let right = gtk::GestureClick::new();
    right.set_button(3);
    right.connect_released(|_, _, _, _| emit("key back"));
    picture.add_controller(right);

    // Where the pointer is, for scrolling there.
    let pointer = Rc::new(Cell::new((0.5_f64, 0.5_f64)));
    let motion = gtk::EventControllerMotion::new();
    motion.connect_motion({
        let (pointer, picture, video) = (pointer.clone(), picture.clone(), video.clone());
        move |_, x, y| {
            if let Some(p) = to_video(&picture, video.get(), x, y) {
                pointer.set(p);
            }
        }
    });
    picture.add_controller(motion);
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    // Without live scrolling: steps gathered into one swipe at a time (each takes a moment to
    // perform there, and they'd pile up).
    let gathered = Rc::new(Cell::new(0.0_f64));
    scroll.connect_scroll({
        let live = live.clone();
        move |scroll, dx, dy| {
            let (dx, dy) = (wheel_steps(scroll, dx), wheel_steps(scroll, dy));
            let (x, y) = pointer.get();
            if live.get() {
                emit(&format!("scroll {x:.4} {y:.4} {dx:.3} {dy:.3}"));
                return gtk::glib::Propagation::Stop;
            }
            let waiting = gathered.get() != 0.0;
            gathered.set(gathered.get() + dy);
            if !waiting && dy != 0.0 {
                let gathered = gathered.clone();
                gtk::glib::timeout_add_local_once(SWIPE_EVERY, move || {
                    if let Some(line) = scroll_swipe(x, y, gathered.take()) {
                        emit(&line);
                    }
                });
            }
            gtk::glib::Propagation::Stop
        }
    });
    picture.add_controller(scroll);

    // Typing goes to the phone's focused text field. Captured before any widget sees the key,
    // so Space and Enter never press a button in the window.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let (live, picture, menu) = (live.clone(), picture.clone(), menu.clone());
        move |_, key, _, state| {
            if menu.is_open() {
                return gtk::glib::Propagation::Proceed;
            }
            if is_paste(key, state) {
                paste(&picture.clipboard());
                return gtk::glib::Propagation::Stop;
            }
            match phone_key_line(key, state, live.get()) {
                Some(line) => {
                    emit(&line);
                    gtk::glib::Propagation::Stop
                }
                None => gtk::glib::Propagation::Proceed,
            }
        }
    });
    window.add_controller(keys);
}

/// How often gathered scrolling becomes a swipe, for phones that don't take it live.
const SWIPE_EVERY: std::time::Duration = std::time::Duration::from_millis(150);

/// Scrolling by `steps` as a short swipe from the pointer.
fn scroll_swipe(x: f64, y: f64, steps: f64) -> Option<String> {
    let to = (y - steps.clamp(-4.0, 4.0) * 0.12).clamp(0.02, 0.98);
    ((to - y).abs() > 0.005).then(|| format!("swipe 120 {x:.4} {y:.4} {x:.4} {to:.4}"))
}

/// The left button as a finger.
fn connect_finger(picture: &gtk::Picture, video: &Rc<Cell<(u32, u32)>>, live: &Rc<Cell<bool>>) {
    let drag = gtk::GestureDrag::new();
    drag.set_button(1);
    // Live: where the finger is, while it's down.
    let finger: Rc<Cell<Option<(f64, f64)>>> = Rc::default();
    // Not live: the whole stroke, sent when it ends.
    let stroke: Rc<RefCell<Option<Stroke>>> = Rc::default();

    drag.connect_drag_begin({
        let (stroke, finger, picture) = (stroke.clone(), finger.clone(), picture.clone());
        let (video, live) = (video.clone(), live.clone());
        move |_, x, y| {
            let at = to_video(&picture, video.get(), x, y);
            if live.get() {
                finger.set(at);
                if let Some((fx, fy)) = at {
                    emit(&format!("touch down {fx:.4} {fy:.4}"));
                }
            } else {
                *stroke.borrow_mut() = at.map(|p| (Instant::now(), vec![p], (x, y)));
            }
        }
    });
    drag.connect_drag_update({
        let (stroke, finger) = (stroke.clone(), finger.clone());
        let (picture, video) = (picture.clone(), video.clone());
        move |gesture, dx, dy| {
            let Some((x, y)) = gesture.start_point() else {
                return;
            };
            // Past the edge stays on the edge: that's how the phone's own edge swipes end.
            let Some((fx, fy)) = video_point(&picture, video.get(), x + dx, y + dy)
                .map(|(fx, fy)| (fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0)))
            else {
                return;
            };
            if finger.get().is_some_and(|at| at != (fx, fy)) {
                finger.set(Some((fx, fy)));
                emit(&format!("touch move {fx:.4} {fy:.4}"));
            }
            if let Some((_, points, _)) = stroke.borrow_mut().as_mut() {
                points.push((fx, fy));
                if points.len() >= 2 * MAX_POINTS {
                    thin(points);
                }
            }
        }
    });
    // The desktop took the pointer away (a drag began, another window came up): not a touch
    // after all. GTK ends the gesture right after this.
    drag.connect_cancel({
        let (stroke, finger) = (stroke.clone(), finger.clone());
        move |_, _| {
            if let Some((x, y)) = finger.take() {
                emit(&format!("touch cancel {x:.4} {y:.4}"));
            }
            stroke.borrow_mut().take();
        }
    });
    drag.connect_drag_end(move |_, dx, dy| {
        if let Some((x, y)) = finger.take() {
            emit(&format!("touch up {x:.4} {y:.4}"));
        }
        let Some((started, mut points, _)) = stroke.borrow_mut().take() else {
            return;
        };
        let held = started.elapsed().as_millis();
        let first = points[0];
        if dx.hypot(dy) < TAP_SLOP || points.len() < 2 {
            let kind = if held >= LONG_PRESS_MS { "long" } else { "tap" };
            emit(&format!("{kind} {:.4} {:.4}", first.0, first.1));
        } else {
            if points.len() > MAX_POINTS {
                thin(&mut points);
            }
            let path: Vec<String> = points
                .iter()
                .map(|(x, y)| format!("{x:.4} {y:.4}"))
                .collect();
            emit(&format!(
                "swipe {} {}",
                held.clamp(50, 5000),
                path.join(" ")
            ));
        }
    });
    picture.add_controller(drag);
}

/// Every other point of a stroke, its last one kept.
fn thin(points: &mut Vec<(f64, f64)>) {
    let last = points.len().saturating_sub(1);
    let mut i = 0;
    points.retain(|_| {
        let keep = i % 2 == 0 || i == last;
        i += 1;
        keep
    });
}

/// What a key press sends to a phone. Shortcuts and the keys a phone's own buttons don't have
/// (Tab, Home, F5…) only to one that takes them (`live`).
fn phone_key_line(key: gtk::gdk::Key, state: gtk::gdk::ModifierType, live: bool) -> Option<String> {
    use gtk::gdk::{Key, ModifierType as M};
    let shortcut = state.intersects(M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK);
    let plain = !shortcut && !state.contains(M::SHIFT_MASK);
    if plain || !live {
        let name = match key {
            Key::Return | Key::KP_Enter => Some("enter"),
            Key::BackSpace => Some("backspace"),
            Key::Delete | Key::KP_Delete => Some("delete"),
            Key::Left | Key::KP_Left => Some("left"),
            Key::Right | Key::KP_Right => Some("right"),
            Key::Up | Key::KP_Up => Some("up"),
            Key::Down | Key::KP_Down => Some("down"),
            _ => None,
        };
        if let Some(name) = name {
            return Some(format!("key {name}"));
        }
    }
    if key == Key::Escape {
        return Some("key back".to_owned());
    }
    if let Some(name) = special_name(key).filter(|n| shortcut || n != "space") {
        return live.then(|| format!("combo {} key {name}", modifiers_word(state)));
    }
    let c = key.to_unicode().filter(|c| !c.is_control())?;
    if !shortcut {
        return Some(format!("text {c}"));
    }
    live.then(|| format!("combo {} text {}", modifiers_word(state), c.to_lowercase()))
}

/// Ctrl+V or Shift+Insert: this PC's clipboard, typed into the phone (its own may differ).
fn is_paste(key: gtk::gdk::Key, state: gtk::gdk::ModifierType) -> bool {
    use gtk::gdk::{Key, ModifierType as M};
    (matches!(key, Key::v | Key::V) && state.contains(M::CONTROL_MASK))
        || (matches!(key, Key::Insert | Key::KP_Insert) && state.contains(M::SHIFT_MASK))
}

fn paste(clipboard: &gtk::gdk::Clipboard) {
    clipboard.read_text_async(None::<&gtk::gio::Cancellable>, |text| {
        if let Ok(Some(text)) = text {
            for piece in paste_pieces(&text) {
                emit(&format!("paste {piece}"));
            }
        }
    });
}

/// The clipboard's text in messages small enough to send, line breaks and backslashes escaped.
fn paste_pieces(text: &str) -> Vec<String> {
    let text = text.replace("\r\n", "\n");
    let mut pieces = Vec::new();
    let (mut piece, mut size, mut total) = (String::new(), 0, 0);
    for c in text.chars().map(|c| if c == '\r' { '\n' } else { c }) {
        if total + c.len_utf8() > PASTE_MAX {
            break;
        }
        if size + c.len_utf8() > PASTE_PIECE {
            pieces.push(std::mem::take(&mut piece));
            size = 0;
        }
        match c {
            '\n' => piece.push_str("\\n"),
            '\\' => piece.push_str("\\\\"),
            c => piece.push(c),
        }
        size += c.len_utf8();
        total += c.len_utf8();
    }
    if !piece.is_empty() {
        pieces.push(piece);
    }
    pieces
}

/// The mouse button a GTK button number is, by name.
fn button_name(button: u32) -> Option<&'static str> {
    match button {
        1 => Some("left"),
        2 => Some("middle"),
        3 => Some("right"),
        _ => None,
    }
}

/// Held modifiers as `ctrl+alt+shift+super` (or `-` for none).
fn modifiers_word(state: gtk::gdk::ModifierType) -> String {
    use gtk::gdk::ModifierType as M;
    let held: Vec<&str> = [
        (M::CONTROL_MASK, "ctrl"),
        (M::ALT_MASK, "alt"),
        (M::SHIFT_MASK, "shift"),
        (M::SUPER_MASK, "super"),
    ]
    .into_iter()
    .filter_map(|(mask, name)| state.contains(mask).then_some(name))
    .collect();
    if held.is_empty() {
        "-".to_owned()
    } else {
        held.join("+")
    }
}

/// A key that isn't text, by the name pairlyd knows.
fn special_name(key: gtk::gdk::Key) -> Option<String> {
    use gtk::gdk::Key;
    let name = match key {
        Key::Return | Key::KP_Enter => "enter",
        Key::BackSpace => "backspace",
        Key::Delete | Key::KP_Delete => "delete",
        Key::Tab | Key::ISO_Left_Tab => "tab",
        Key::Escape => "escape",
        Key::Left | Key::KP_Left => "left",
        Key::Right | Key::KP_Right => "right",
        Key::Up | Key::KP_Up => "up",
        Key::Down | Key::KP_Down => "down",
        Key::Home | Key::KP_Home => "home",
        Key::End | Key::KP_End => "end",
        Key::Page_Up | Key::KP_Page_Up => "page_up",
        Key::Page_Down | Key::KP_Page_Down => "page_down",
        Key::space => "space",
        Key::AudioRaiseVolume => "volume_up",
        Key::AudioLowerVolume => "volume_down",
        Key::AudioMute => "mute",
        _ => {
            // F1 … F24.
            let name = key.name()?;
            let n: u8 = name.strip_prefix('F')?.parse().ok()?;
            return (1..=24).contains(&n).then(|| format!("f{n}"));
        }
    };
    Some(name.to_owned())
}

/// What a key press sends to another PC, if anything: special keys and shortcuts with the
/// modifiers held, plain characters as text (Shift is already in them).
fn pc_key_line(key: gtk::gdk::Key, state: gtk::gdk::ModifierType) -> Option<String> {
    let mods = modifiers_word(state);
    let shortcut = ["ctrl", "alt", "super"].iter().any(|m| mods.contains(m));
    if let Some(name) = special_name(key) {
        // A plain Space is text.
        return Some(if name == "space" && !shortcut {
            "combo - text  ".to_owned()
        } else {
            format!("combo {mods} key {name}")
        });
    }
    let c = key.to_unicode().filter(|c| !c.is_control())?;
    Some(if shortcut {
        // Ctrl+Shift+T comes as "T": the key is "t", Shift is in the modifiers.
        format!("combo {mods} text {}", c.to_lowercase())
    } else {
        format!("combo - text {c}")
    })
}

/// A mouse button held down on another PC, and where (on the video).
type HeldButton = (&'static str, (f64, f64));

/// Another PC: the pointer, its buttons, the wheel and the keyboard (shortcuts included) go
/// there as they are.
fn connect_pc_input(
    picture: &gtk::Picture,
    window: &adw::Window,
    video: &Rc<Cell<(u32, u32)>>,
    control: &Rc<Control>,
    menu: &ResolutionMenu,
) {
    // On the video, held to its edges (a drag may go past them).
    let point = {
        let (picture, video) = (picture.clone(), video.clone());
        move |x: f64, y: f64| {
            video_point(&picture, video.get(), x, y)
                .map(|(fx, fy)| (fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0)))
        }
    };
    // Buttons held down there (and where), let go if this window loses focus mid-drag.
    let held: Rc<RefCell<Vec<HeldButton>>> = Rc::default();

    let motion = gtk::EventControllerMotion::new();
    motion.connect_motion({
        let (picture, video, point, held) =
            (picture.clone(), video.clone(), point.clone(), held.clone());
        move |_, x, y| {
            // Outside the video only while dragging.
            let at = if held.borrow().is_empty() {
                to_video(&picture, video.get(), x, y)
            } else {
                point(x, y)
            };
            if let Some((fx, fy)) = at {
                emit(&format!("move {fx:.4} {fy:.4}"));
            }
        }
    });
    picture.add_controller(motion);

    // Any button: pressed where it happens, released where the pointer is then.
    let drag = gtk::GestureDrag::new();
    drag.set_button(0);
    drag.connect_drag_begin({
        let (point, held) = (point.clone(), held.clone());
        move |gesture, x, y| {
            let (Some(name), Some((fx, fy))) = (button_name(gesture.current_button()), point(x, y))
            else {
                return;
            };
            held.borrow_mut().push((name, (fx, fy)));
            emit(&format!("button {name} press {fx:.4} {fy:.4}"));
        }
    });
    drag.connect_drag_end({
        let held = held.clone();
        move |gesture, dx, dy| {
            let Some(name) = button_name(gesture.current_button()) else {
                return;
            };
            held.borrow_mut().retain(|(b, _)| *b != name);
            let at = gesture
                .start_point()
                .and_then(|(x, y)| point(x + dx, y + dy));
            if let Some((fx, fy)) = at {
                emit(&format!("button {name} release {fx:.4} {fy:.4}"));
            }
        }
    });
    picture.add_controller(drag);
    window.connect_is_active_notify({
        let held = held.clone();
        move |w| {
            if !w.is_active() {
                for (name, (fx, fy)) in held.borrow_mut().drain(..) {
                    emit(&format!("button {name} release {fx:.4} {fy:.4}"));
                }
            }
        }
    });

    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    scroll.connect_scroll(|scroll, dx, dy| {
        let (dx, dy) = (wheel_steps(scroll, dx), wheel_steps(scroll, dy));
        emit(&format!("wheel {dx:.3} {dy:.3}"));
        gtk::glib::Propagation::Stop
    });
    picture.add_controller(scroll);

    // Keys go over as they're pressed. The Super key alone (pressed and let go with nothing in
    // between) opens the Start menu or overview there. Captured before any widget sees them.
    let lone_super = Rc::new(Cell::new(false));
    let release = Rc::new(RefCell::new(CtrlAlt::default()));
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let (lone_super, release) = (lone_super.clone(), release.clone());
        let menu = menu.clone();
        move |_, key, _, state| {
            use gtk::gdk::Key;
            if menu.is_open() {
                return gtk::glib::Propagation::Proceed;
            }
            release.borrow_mut().pressed(key);
            let is_super = matches!(key, Key::Super_L | Key::Super_R);
            lone_super.set(is_super);
            let modifier = matches!(
                key,
                Key::Control_L
                    | Key::Control_R
                    | Key::Shift_L
                    | Key::Shift_R
                    | Key::Alt_L
                    | Key::Alt_R
                    | Key::Meta_L
                    | Key::Meta_R
                    | Key::ISO_Level3_Shift
                    | Key::Caps_Lock
                    | Key::Num_Lock
            );
            if !(is_super || modifier) {
                match pc_key_line(key, state) {
                    Some(line) => emit(&line),
                    None => return gtk::glib::Propagation::Proceed,
                }
            }
            gtk::glib::Propagation::Stop
        }
    });
    keys.connect_key_released({
        let control = control.clone();
        move |_, key, _, _| {
            use gtk::gdk::Key;
            if matches!(key, Key::Super_L | Key::Super_R) && lone_super.replace(false) {
                emit("combo super");
            }
            // Ctrl+Alt on their own: out of Control mode (Ctrl+Alt+anything goes there).
            if release.borrow_mut().released(key) && control.on.get() {
                control.set(false);
            }
        }
    });
    window.add_controller(keys);

    // Touchpad swipes with several fingers, in Control mode (the desktop leaves them to this
    // window then): one gesture each, by where the fingers went.
    let swipe = Rc::new(Cell::new((0_u32, 0.0_f64, 0.0_f64)));
    let gestures = gtk::EventControllerLegacy::new();
    gestures.connect_event({
        let control = control.clone();
        move |_, event| {
            use gtk::gdk::TouchpadGesturePhase as Phase;
            let Some(event) = event.downcast_ref::<gtk::gdk::TouchpadEvent>() else {
                return gtk::glib::Propagation::Proceed;
            };
            if event.event_type() != gtk::gdk::EventType::TouchpadSwipe {
                return gtk::glib::Propagation::Proceed;
            }
            let (fingers, x, y) = swipe.get();
            match event.gesture_phase() {
                Phase::Begin => swipe.set((event.n_fingers(), 0.0, 0.0)),
                Phase::Update => {
                    let (dx, dy) = event.deltas();
                    swipe.set((fingers, x + dx, y + dy));
                }
                Phase::End => {
                    if let Some(line) = gesture_line(fingers, x, y)
                        && control.on.get()
                    {
                        emit(&line);
                    }
                    swipe.set((0, 0.0, 0.0));
                }
                _ => swipe.set((0, 0.0, 0.0)),
            }
            gtk::glib::Propagation::Stop
        }
    });
    window.add_controller(gestures);
}

/// A finished touchpad swipe as a line for pairlyd: 3 or more fingers, far enough.
fn gesture_line(fingers: u32, dx: f64, dy: f64) -> Option<String> {
    if fingers < 3 || dx.hypot(dy) < SWIPE_DISTANCE {
        return None;
    }
    let direction = if dx.abs() >= dy.abs() {
        if dx < 0.0 { "left" } else { "right" }
    } else if dy < 0.0 {
        "up"
    } else {
        "down"
    };
    Some(format!("gesture {} {direction}", fingers.min(5)))
}

/// Ctrl and Alt pressed together and let go with no other key in between.
#[derive(Default)]
struct CtrlAlt {
    ctrl: bool,
    alt: bool,
    both: bool,
    other: bool,
}

impl CtrlAlt {
    fn pressed(&mut self, key: gtk::gdk::Key) {
        use gtk::gdk::Key;
        match key {
            Key::Control_L | Key::Control_R => self.ctrl = true,
            Key::Alt_L | Key::Alt_R => self.alt = true,
            _ => self.other = true,
        }
        if self.ctrl && self.alt {
            self.both = true;
        }
    }

    /// Whether this release completes a lone Ctrl+Alt.
    fn released(&mut self, key: gtk::gdk::Key) -> bool {
        use gtk::gdk::Key;
        match key {
            Key::Control_L | Key::Control_R => self.ctrl = false,
            Key::Alt_L | Key::Alt_R => self.alt = false,
            _ => return false,
        }
        if self.ctrl || self.alt {
            return false;
        }
        let lone = self.both && !self.other;
        *self = Self::default();
        lone
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::gdk::Key;

    #[test]
    fn ctrl_alt_alone_releases_but_ctrl_alt_t_doesnt() {
        let mut c = CtrlAlt::default();
        c.pressed(Key::Control_L);
        c.pressed(Key::Alt_L);
        assert!(!c.released(Key::Alt_L), "Ctrl still held");
        assert!(
            c.released(Key::Control_L),
            "both let go, nothing else pressed"
        );

        // Ctrl+Alt+T: a shortcut for the other PC.
        c.pressed(Key::Control_L);
        c.pressed(Key::Alt_L);
        c.pressed(Key::t);
        assert!(!c.released(Key::t));
        assert!(!c.released(Key::Alt_L));
        assert!(!c.released(Key::Control_L));

        // Ctrl alone, or Alt alone: nothing.
        c.pressed(Key::Control_L);
        assert!(!c.released(Key::Control_L));
        c.pressed(Key::Alt_R);
        assert!(!c.released(Key::Alt_R));
    }

    #[test]
    fn the_stream_says_what_it_is() {
        let numbers = [1920_u32, 1080].map(u32::to_be_bytes).concat();
        let screen = Started::read(&[&numbers[..], &[0, 1, 2, 0xd0]].concat()).expect("reads");
        assert_eq!((screen.width, screen.height), (1920, 1080));
        assert!(!screen.live && screen.resizable);
        assert_eq!(screen.resolution, 720);
        // From a pairlyd that is still running from before the update.
        let screen = Started::read(&[&numbers[..], &[1]].concat()).expect("reads");
        assert!(screen.live && !screen.resizable);
        assert_eq!(screen.resolution, 0);
        assert!(Started::read(&numbers[..7]).is_none());
    }

    #[test]
    fn phone_keys_and_shortcuts() {
        use gtk::gdk::ModifierType as M;
        let line = |key, state, live| phone_key_line(key, state, live);
        let none = M::empty();
        assert_eq!(line(Key::a, none, false).as_deref(), Some("text a"));
        assert_eq!(line(Key::space, none, true).as_deref(), Some("text  "));
        assert_eq!(line(Key::A, M::SHIFT_MASK, true).as_deref(), Some("text A"));
        assert_eq!(line(Key::Escape, none, true).as_deref(), Some("key back"));
        assert_eq!(line(Key::Return, none, true).as_deref(), Some("key enter"));
        // Ctrl+C mustn't type a "c" on a phone that can't take shortcuts.
        assert_eq!(line(Key::c, M::CONTROL_MASK, false), None);
        assert_eq!(
            line(Key::c, M::CONTROL_MASK, true).as_deref(),
            Some("combo ctrl text c")
        );
        assert_eq!(
            line(Key::Left, M::SHIFT_MASK, true).as_deref(),
            Some("combo shift key left")
        );
        assert_eq!(
            line(Key::Tab, none, true).as_deref(),
            Some("combo - key tab")
        );
        assert_eq!(line(Key::Tab, none, false), None);
        assert_eq!(line(Key::Shift_L, none, true), None);
        assert!(is_paste(Key::v, M::CONTROL_MASK) && !is_paste(Key::v, none));
    }

    #[test]
    fn pasted_text_is_escaped_and_split() {
        assert_eq!(paste_pieces("a\r\nb\\n"), ["a\\nb\\\\n"]);
        assert!(paste_pieces("").is_empty());
        let long = "é".repeat(1000);
        let pieces = paste_pieces(&long);
        assert!(pieces.iter().all(|p| p.len() <= PASTE_PIECE));
        assert_eq!(pieces.concat(), long);
    }

    #[test]
    fn long_strokes_are_thinned_not_cut() {
        let mut points: Vec<(f64, f64)> = (0..240).map(|i| (f64::from(i), 0.0)).collect();
        thin(&mut points);
        assert_eq!(points.len(), 121);
        assert_eq!(points.last(), Some(&(239.0, 0.0)));
        assert_eq!(scroll_swipe(0.5, 0.5, 0.0), None);
        assert_eq!(
            scroll_swipe(0.5, 0.5, 1.0).as_deref(),
            Some("swipe 120 0.5000 0.5000 0.5000 0.3800")
        );
    }

    #[test]
    fn swipes_become_gestures() {
        assert_eq!(
            gesture_line(4, -200.0, 10.0).as_deref(),
            Some("gesture 4 left")
        );
        assert_eq!(
            gesture_line(3, 5.0, -150.0).as_deref(),
            Some("gesture 3 up")
        );
        assert_eq!(gesture_line(2, -200.0, 0.0), None, "two fingers scroll");
        assert_eq!(gesture_line(4, -20.0, 5.0), None, "too short");
    }
}
