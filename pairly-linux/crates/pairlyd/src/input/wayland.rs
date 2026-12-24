//! Wayland backend: the virtual pointer and virtual keyboard protocols, offered by wlroots-based
//! compositors (Hyprland, Sway, river, …). No root, no portal prompt.
//!
//! The keyboard is a US one, every key where a real one has it: Hyprland looks its shortcuts up
//! by the key's place in the PC's own layout, not by what our keymap says is there. Characters
//! a US keyboard can't type (accents, emoji, other scripts) get spare keys, added as needed, so
//! any text types correctly whatever the PC's layout is.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

use evdev::KeyCode;
use pairly_plugins::input::{
    ButtonAction, KeyInput, MouseButton, PointerButton, PointerMotion, SpecialKey,
};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

/// Where each monitor sits in the desktop (from `wl_output.geometry`).
#[derive(Default)]
struct State {
    positions: HashMap<u32, (i32, i32)>,
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Geometry { x, y, .. } = event {
            state.positions.insert(output.id().protocol_id(), (x, y));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

fn connect() -> Option<Connection> {
    let display = crate::clipboard::wayland_display()?;
    let path = if display.starts_with('/') {
        PathBuf::from(display)
    } else {
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display)
    };
    Connection::from_socket(UnixStream::connect(path).ok()?).ok()
}

pub struct Devices {
    conn: Connection,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    keymap: Keymap,
    start: Instant,
    /// For pointers tied to one monitor (placing the pointer at a spot on it).
    seat: wl_seat::WlSeat,
    pointers: ZwlrVirtualPointerManagerV1,
    qh: QueueHandle<State>,
    /// Each monitor and where it is in the desktop.
    outputs: Vec<(wl_output::WlOutput, (i32, i32))>,
    /// Pointers tied to a monitor, by its position.
    placed: HashMap<(i32, i32), ZwlrVirtualPointerV1>,
}

pub fn open() -> Result<Devices, String> {
    let conn = connect().ok_or("no Wayland display")?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("Wayland registry: {e}"))?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals
        .bind(&qh, 1..=1, ())
        .map_err(|_| "the compositor has no seat")?;
    let pointers: ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=2, ()).map_err(|_| {
        "the compositor doesn't offer virtual pointers (wlroots-based ones like Hyprland and Sway do)"
    })?;
    let keyboards: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|_| "the compositor doesn't offer virtual keyboards")?;
    let pointer = pointers.create_virtual_pointer(Some(&seat), &qh, ());
    let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
    // Every monitor, to find the one being shared.
    let outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == wl_output::WlOutput::interface().name)
            .map(|g| globals.registry().bind(g.name, g.version.min(4), &qh, ()))
            .collect()
    });
    let mut state = State::default();
    let mut devices = Devices {
        conn,
        pointer,
        keyboard,
        keymap: Keymap::default(),
        start: Instant::now(),
        seat,
        pointers,
        qh: qh.clone(),
        outputs: Vec::new(),
        placed: HashMap::new(),
    };
    devices.upload_keymap()?;
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland: {e}"))?;
    devices.outputs = outputs
        .into_iter()
        .map(|o| {
            let at = state
                .positions
                .get(&o.id().protocol_id())
                .copied()
                .unwrap_or((0, 0));
            (o, at)
        })
        .collect();
    Ok(devices)
}

// Linux evdev button codes.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

// Real modifier bits in the "complete" compatibility map.
const MOD_SHIFT: u32 = 1;
const MOD_CONTROL: u32 = 1 << 2;
const MOD_ALT: u32 = 1 << 3;
const MOD_SUPER: u32 = 1 << 6;

impl Devices {
    fn time(&self) -> u32 {
        u32::try_from(self.start.elapsed().as_millis() % u128::from(u32::MAX)).unwrap_or(0)
    }

    fn motion_inner(&self, m: PointerMotion) {
        let t = self.time();
        if m.dx != 0.0 || m.dy != 0.0 {
            self.pointer.motion(t, f64::from(m.dx), f64::from(m.dy));
        }
        if m.scroll_x != 0.0 || m.scroll_y != 0.0 {
            self.pointer.axis_source(wl_pointer::AxisSource::Finger);
            if m.scroll_y != 0.0 {
                self.pointer
                    .axis(t, wl_pointer::Axis::VerticalScroll, f64::from(m.scroll_y));
            }
            if m.scroll_x != 0.0 {
                self.pointer
                    .axis(t, wl_pointer::Axis::HorizontalScroll, f64::from(m.scroll_x));
            }
        }
        self.pointer.frame();
    }

    fn button_inner(&self, b: PointerButton) {
        let code = match b.button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
        };
        let press = |state| {
            self.pointer.button(self.time(), code, state);
            self.pointer.frame();
        };
        match b.action {
            ButtonAction::Press => press(wl_pointer::ButtonState::Pressed),
            ButtonAction::Release => press(wl_pointer::ButtonState::Released),
            ButtonAction::Click => {
                press(wl_pointer::ButtonState::Pressed);
                press(wl_pointer::ButtonState::Released);
            }
        }
    }

    fn upload_keymap(&mut self) -> Result<(), String> {
        let text = self.keymap.render();
        let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("no XDG_RUNTIME_DIR")?);
        let path = dir.join(format!("pairly-keymap-{}", std::process::id()));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| e.to_string())?;
        // The compositor maps the file through the fd; the name isn't needed.
        let _ = std::fs::remove_file(&path);
        use std::io::Write;
        (&file)
            .write_all(text.as_bytes())
            .map_err(|e| e.to_string())?;
        (&file).write_all(&[0]).map_err(|e| e.to_string())?;
        let size = u32::try_from(text.len() + 1).map_err(|e| e.to_string())?;
        self.keyboard
            .keymap(wl_keyboard::KeymapFormat::XkbV1.into(), file.as_fd(), size);
        Ok(())
    }

    fn press(&self, code: u32, down: bool) {
        self.keyboard.key(self.time(), code, u32::from(down));
    }

    /// Press and let go, with Shift around it if `shift` (over the modifiers `held` already).
    fn tap(&self, Tap { code, shift }: Tap, held: u32) {
        let shift = shift && held & MOD_SHIFT == 0;
        if shift {
            self.press(SHIFT, true);
            self.keyboard.modifiers(held | MOD_SHIFT, 0, 0, 0);
        }
        self.press(code, true);
        self.press(code, false);
        if shift {
            self.press(SHIFT, false);
            self.keyboard.modifiers(held, 0, 0, 0);
        }
    }

    fn key_inner(&mut self, k: &KeyInput) -> Result<(), String> {
        let text: Vec<char> = k
            .text
            .as_deref()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            .collect();
        let m = k.modifiers;
        let held: Vec<(u32, u32)> = [
            (m.shift, SHIFT, MOD_SHIFT),
            (m.ctrl, u32::from(KeyCode::KEY_LEFTCTRL.0), MOD_CONTROL),
            (m.alt, u32::from(KeyCode::KEY_LEFTALT.0), MOD_ALT),
            (m.logo, u32::from(KeyCode::KEY_LEFTMETA.0), MOD_SUPER),
        ]
        .into_iter()
        .filter_map(|(on, code, bit)| on.then_some((code, bit)))
        .collect();
        // A new keymap clears what's held, so the first characters get theirs before that.
        let (mut taps, mut done) = self.keys_for(&text)?;
        if let Some(special) = k.key {
            let code = special_code(special);
            taps.insert(0, Tap { code, shift: false });
        }
        let mask = held.iter().fold(0, |mask, (_, bit)| mask | bit);
        for (code, _) in &held {
            self.press(*code, true);
        }
        if mask != 0 {
            self.keyboard.modifiers(mask, 0, 0, 0);
        }
        loop {
            for tap in taps {
                self.tap(tap, mask);
            }
            if done >= text.len() {
                break;
            }
            // More different characters than spare keys: the next lot.
            let more;
            (taps, more) = self.keys_for(&text[done..])?;
            done += more;
        }
        for (code, _) in held.iter().rev() {
            self.press(*code, false);
        }
        if mask != 0 {
            self.keyboard.modifiers(0, 0, 0, 0);
        }
        Ok(())
    }

    /// The keys that type the start of `text`, and how many characters that covers (at least
    /// one). Uploads the keymap if it gained any.
    fn keys_for(&mut self, text: &[char]) -> Result<(Vec<Tap>, usize), String> {
        let (taps, changed) = self.keymap.fit(text);
        if changed {
            self.upload_keymap()?;
        }
        let covered = taps.len();
        Ok((taps, covered))
    }
}

impl super::Backend for Devices {
    fn name(&self) -> &'static str {
        "Wayland virtual input"
    }

    fn motion(&mut self, m: PointerMotion) -> Result<(), String> {
        self.motion_inner(m);
        self.conn.flush().map_err(|e| e.to_string())
    }

    fn button(&mut self, b: PointerButton) -> Result<(), String> {
        self.button_inner(b);
        self.conn.flush().map_err(|e| e.to_string())
    }

    fn key(&mut self, k: &KeyInput) -> Result<(), String> {
        self.key_inner(k)?;
        self.conn.flush().map_err(|e| e.to_string())
    }

    fn place(&mut self, monitor: (i32, i32), fx: f32, fy: f32) -> Result<(), String> {
        if self.pointers.version() < 2 {
            return Err("the compositor can't place the pointer on a monitor".into());
        }
        // The monitor at that position (or the only/first one).
        let output = self
            .outputs
            .iter()
            .find(|(_, at)| *at == monitor)
            .or_else(|| self.outputs.first())
            .map(|(o, _)| o.clone())
            .ok_or("no monitor")?;
        let pointer = self.placed.entry(monitor).or_insert_with(|| {
            self.pointers.create_virtual_pointer_with_output(
                Some(&self.seat),
                Some(&output),
                &self.qh,
                (),
            )
        });
        // Positions are fractions of that monitor; the compositor scales them.
        let scale = |f: f32| (f.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u32;
        let t = u32::try_from(self.start.elapsed().as_millis() % u128::from(u32::MAX)).unwrap_or(0);
        pointer.motion_absolute(
            t,
            scale(fx),
            scale(fy),
            u32::from(u16::MAX),
            u32::from(u16::MAX),
        );
        pointer.frame();
        self.conn.flush().map_err(|e| e.to_string())
    }
}

const SHIFT: u32 = KeyCode::KEY_LEFTSHIFT.0 as u32;

/// One key to press: its evdev code, and whether Shift goes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tap {
    code: u32,
    shift: bool,
}

fn special_code(k: SpecialKey) -> u32 {
    match k {
        // F13 to F24 follow each other, apart from the first twelve.
        SpecialKey::F(n @ 13..) => 170 + u32::from(n.min(24)),
        k => u32::from(super::uinput::special(k).0),
    }
}

/// The keys that aren't characters, with what they carry (alone, and with Shift).
const SPECIAL: [(SpecialKey, &str); 17] = [
    (SpecialKey::Enter, "Return"),
    (SpecialKey::Backspace, "BackSpace"),
    (SpecialKey::Delete, "Delete"),
    (SpecialKey::Tab, "Tab, ISO_Left_Tab"),
    (SpecialKey::Escape, "Escape"),
    (SpecialKey::Left, "Left"),
    (SpecialKey::Right, "Right"),
    (SpecialKey::Up, "Up"),
    (SpecialKey::Down, "Down"),
    (SpecialKey::Home, "Home"),
    (SpecialKey::End, "End"),
    (SpecialKey::PageUp, "Prior"),
    (SpecialKey::PageDown, "Next"),
    (SpecialKey::Space, "space"),
    (SpecialKey::VolumeUp, "XF86AudioRaiseVolume"),
    (SpecialKey::VolumeDown, "XF86AudioLowerVolume"),
    (SpecialKey::Mute, "XF86AudioMute"),
];

const MODIFIERS: [(KeyCode, &str, &str); 4] = [
    (KeyCode::KEY_LEFTSHIFT, "Shift_L", "Shift"),
    (KeyCode::KEY_LEFTCTRL, "Control_L", "Control"),
    (KeyCode::KEY_LEFTALT, "Alt_L", "Mod1"),
    (KeyCode::KEY_LEFTMETA, "Super_L", "Mod4"),
];

/// Keys for characters a US keyboard doesn't have. A desktop may take the key at one of these
/// for a shortcut of its own, so they're ones that mean nothing on most keyboards (or the
/// keypad's): never media keys, Print Screen or modifiers.
const SPARE: [u32; 41] = [
    71, 72, 73, 75, 76, 77, 79, 80, 81, 82, 83, 86, 89, 90, 91, 92, 93, 94, 95, 101, 112, 117, 118,
    121, 122, 123, 124, 141, 146, 160, 170, 175, 176, 196, 197, 198, 199, 211, 214, 222, 240,
];

/// What the keyboard's keys carry: a US keyboard, and in its spare keys the other characters.
#[derive(Default)]
struct Keymap {
    /// `extra[i]` is on `SPARE[i]`.
    extra: Vec<char>,
}

impl Keymap {
    /// The keys for the start of `text`: as many characters as the spare keys can carry at once
    /// (at least one), one key each. Also whether the keymap changed.
    fn fit(&mut self, text: &[char]) -> (Vec<Tap>, bool) {
        let mut taps = Vec::with_capacity(text.len());
        let mut changed = false;
        for &c in text {
            if let Some((key, shift)) = super::uinput::us_key(c) {
                let code = u32::from(key.0);
                taps.push(Tap { code, shift });
                continue;
            }
            let at = match self.extra.iter().position(|e| *e == c) {
                Some(at) => at,
                None => {
                    if self.extra.len() == SPARE.len() {
                        if !taps.is_empty() {
                            break; // these first: they may use what's there now
                        }
                        self.extra.clear();
                    }
                    self.extra.push(c);
                    changed = true;
                    self.extra.len() - 1
                }
            };
            let code = SPARE[at];
            taps.push(Tap { code, shift: false });
        }
        (taps, changed)
    }

    fn render(&self) -> String {
        // By key: what it carries alone, and with Shift.
        let mut keys: BTreeMap<u32, String> = BTreeMap::new();
        let sym = |c: char| format!("U{:04X}", u32::from(c));
        for shifted in [false, true] {
            for c in '!'..='~' {
                if let Some((key, shift)) = super::uinput::us_key(c)
                    && shift == shifted
                {
                    let carries = keys.entry(u32::from(key.0)).or_default();
                    if shifted {
                        carries.push_str(", ");
                    }
                    carries.push_str(&sym(c));
                }
            }
        }
        for (key, name) in SPECIAL {
            keys.insert(special_code(key), name.to_owned());
        }
        for n in 1..=24 {
            keys.insert(special_code(SpecialKey::F(n)), format!("F{n}"));
        }
        for (key, name, _) in MODIFIERS {
            keys.insert(u32::from(key.0), name.to_owned());
        }
        for (code, c) in SPARE.iter().zip(&self.extra) {
            keys.insert(*code, sym(*c));
        }
        let mut keycodes = String::new();
        let mut symbols = String::new();
        for (code, carries) in keys {
            // xkb counts keys from 8.
            keycodes.push_str(&format!("    <K{code}> = {};\n", code + 8));
            symbols.push_str(&format!("    key <K{code}> {{ [ {carries} ] }};\n"));
        }
        for (key, _, modifier) in MODIFIERS {
            symbols.push_str(&format!(
                "    modifier_map {modifier} {{ <K{}> }};\n",
                key.0
            ));
        }
        format!(
            "xkb_keymap {{\n\
             xkb_keycodes \"pairly\" {{\n    minimum = 8;\n    maximum = 255;\n{keycodes}}};\n\
             xkb_types \"pairly\" {{ include \"complete\" }};\n\
             xkb_compatibility \"pairly\" {{ include \"complete\" }};\n\
             xkb_symbols \"pairly\" {{\n{symbols}}};\n\
             }};\n"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pairly_plugins::input::Modifiers;

    #[test]
    fn keys_sit_where_a_real_keyboard_has_them() {
        let text = Keymap::default().render();
        for line in [
            "<K18> = 26;",
            "key <K18> { [ U0065, U0045 ] };",
            "key <K2> { [ U0031, U0021 ] };",
            "key <K15> { [ Tab, ISO_Left_Tab ] };",
            "key <K105> { [ Left ] };",
            "key <K125> { [ Super_L ] };",
            "key <K63> { [ F5 ] };",
            "key <K183> { [ F13 ] };",
            "modifier_map Mod4 { <K125> };",
        ] {
            assert!(text.contains(line), "{line} in {text}");
        }
        // No key may be both a spare one and one of the keyboard's own.
        for code in SPARE {
            assert!(!text.contains(&format!("<K{code}>")), "{code} is taken");
        }
    }

    #[test]
    fn other_characters_get_spare_keys() {
        let mut k = Keymap::default();
        let chars: Vec<char> = "aA?é€é".chars().collect();
        let (taps, changed) = k.fit(&chars);
        assert!(changed);
        let codes: Vec<(u32, bool)> = taps.iter().map(|t| (t.code, t.shift)).collect();
        assert_eq!(
            codes,
            [
                (30, false),
                (30, true),
                (53, true),
                (71, false),
                (72, false),
                (71, false)
            ]
        );
        assert!(k.render().contains("key <K71> { [ U00E9 ] };"));
        assert!(!k.fit(&chars).1, "nothing new");

        // More than fit at once: in several goes, none lost.
        let many: Vec<char> = ('\u{4e00}'..).take(100).collect();
        let (mut done, mut goes) = (0, 0);
        while done < many.len() {
            let (taps, _) = k.fit(&many[done..]);
            assert!(!taps.is_empty());
            for (tap, c) in taps.iter().zip(&many[done..]) {
                let at = SPARE.iter().position(|s| *s == tap.code).expect("spare");
                assert_eq!(k.extra[at], *c);
            }
            done += taps.len();
            goes += 1;
        }
        assert_eq!((done, goes), (100, 3));
    }

    /// On a real Hyprland: `cargo test -p pairlyd -- --ignored shortcuts_reach_hyprland`.
    /// Adds shortcuts nobody has (every modifier held), sends them, and takes them away again.
    #[test]
    #[ignore = "needs a running Hyprland"]
    fn shortcuts_reach_hyprland() {
        use crate::input::Backend;
        let eval = |code: &str| {
            let out = std::process::Command::new("hyprctl")
                .args(["eval", code])
                .output()
                .expect("hyprctl");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let dir = std::env::temp_dir();
        let letter = |c: &str| (None, Some(c.to_owned()));
        let special = |k| (Some(k), None);
        let keys = [
            ("E", letter("e")),
            ("Z", letter("z")),
            ("1", letter("1")),
            ("period", letter(".")),
            ("Tab", special(SpecialKey::Tab)),
            ("RETURN", special(SpecialKey::Enter)),
            ("SPACE", special(SpecialKey::Space)),
            ("left", special(SpecialKey::Left)),
            ("right", special(SpecialKey::Right)),
            ("F5", special(SpecialKey::F(5))),
        ];
        let mut devices = open().expect("virtual input");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut missing = Vec::new();
        for (name, (key, text)) in keys {
            let mark = dir.join(format!("pairly-shortcut-{}-{name}", std::process::id()));
            let combo = format!("SUPER + CTRL + ALT + SHIFT + {name}");
            let said = eval(&format!(
                "hl.bind(\"{combo}\", hl.dsp.exec_cmd(\"touch {}\"))",
                mark.display()
            ));
            assert_eq!(said, "ok", "adding {combo}");
            devices
                .key(&KeyInput {
                    text,
                    key,
                    modifiers: Modifiers {
                        ctrl: true,
                        alt: true,
                        shift: true,
                        logo: true,
                    },
                })
                .expect("send");
            std::thread::sleep(std::time::Duration::from_millis(250));
            eval(&format!("hl.unbind(\"{combo}\")"));
            if std::fs::remove_file(&mark).is_err() {
                missing.push(name);
            }
        }
        assert!(missing.is_empty(), "never arrived: {missing:?}");
    }

    /// Types into a terminal of its own: `cargo test -p pairlyd -- --ignored text_arrives`.
    #[test]
    #[ignore = "needs a Wayland desktop and kitty; takes the focus for a moment"]
    fn text_arrives_as_typed() {
        use crate::input::Backend;
        let file = std::env::temp_dir().join(format!("pairly-typed-{}", std::process::id()));
        let han: String = ('\u{4e00}'..).take(60).collect();
        let text = format!(
            "Hello, World_1! ~/a|b \"q\" W\u{f6}rld \u{20ac}5 \u{928}\u{92e}\u{938}\u{94d}\u{924}\u{947} \u{1f600} {han}?"
        );
        let mut terminal = std::process::Command::new("kitty")
            .args(["--class", "pairly-test", "sh", "-c"])
            .arg(format!("head -n1 > {}", file.display()))
            .spawn()
            .expect("kitty");
        std::thread::sleep(std::time::Duration::from_secs(3));
        let mut devices = open().expect("virtual input");
        for typed in [text.clone(), "\n".to_owned()] {
            devices
                .key(&KeyInput {
                    text: Some(typed),
                    key: None,
                    modifiers: Modifiers::default(),
                })
                .expect("send");
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let got = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = terminal.kill();
        let _ = terminal.wait();
        let _ = std::fs::remove_file(&file);
        assert_eq!(got.trim_end_matches('\n'), text);
    }
}
