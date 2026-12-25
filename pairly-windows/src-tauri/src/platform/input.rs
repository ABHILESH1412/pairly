//! Remote mouse and keyboard: a paired phone moves the pointer, clicks, scrolls and types.
//! The input library isn't thread-safe everywhere, so one thread owns it and takes commands.

use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use pairly_plugins::input::{
    ButtonAction, KeyInput, MouseButton, PointerButton, PointerMotion, SpecialKey,
};

/// One thing to do (also sent to the lock screen's helper: see [`crate::locked`]).
#[derive(serde::Serialize, serde::Deserialize)]
pub enum Cmd {
    Motion(PointerMotion),
    Button(PointerButton),
    Key(KeyInput),
    /// To a place on the desktop, in pixels.
    MoveTo(i32, i32),
    /// Hold the left button through these places, `step` apart.
    Drag(Vec<(i32, i32)>, Duration),
}

pub struct RemoteInput {
    tx: Sender<Cmd>,
}

impl RemoteInput {
    pub fn new() -> Self {
        let (tx, rx) = channel::<Cmd>();
        std::thread::Builder::new()
            .name("pairly-input".into())
            .spawn(move || {
                let Some(mut player) = Player::new() else {
                    return;
                };
                let mut lock_screen = crate::locked::Keys::default();
                for cmd in rx {
                    if crate::locked::locked() {
                        lock_screen.send(&cmd);
                    } else {
                        player.play(cmd);
                    }
                }
            })
            .expect("can start the input thread");
        Self { tx }
    }

    pub fn pointer(&self, motion: PointerMotion) {
        let _ = self.tx.send(Cmd::Motion(motion));
    }

    pub fn button(&self, button: PointerButton) {
        let _ = self.tx.send(Cmd::Button(button));
    }

    pub fn key(&self, key: KeyInput) {
        let _ = self.tx.send(Cmd::Key(key));
    }

    pub fn move_to(&self, (x, y): (i32, i32)) {
        let _ = self.tx.send(Cmd::MoveTo(x, y));
    }

    pub fn drag(&self, points: Vec<(i32, i32)>, step: Duration) {
        if points.len() >= 2 {
            let _ = self.tx.send(Cmd::Drag(points, step));
        }
    }
}

/// Plays input on this thread's desktop.
pub struct Player {
    enigo: Enigo,
    /// Scroll comes as fractional steps: the remainder is kept for the next one.
    sx: f32,
    sy: f32,
    /// Press the keys that write a text, rather than sending it as text.
    #[cfg_attr(not(windows), allow(dead_code))]
    press_text: bool,
}

impl Player {
    fn new() -> Option<Self> {
        match Enigo::new(&Settings::default()) {
            Ok(enigo) => Some(Self {
                enigo,
                sx: 0.0,
                sy: 0.0,
                press_text: false,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "remote input isn't available");
                None
            }
        }
    }

    /// For the lock screen, whose password box may ignore text that no key wrote.
    #[cfg(windows)]
    pub fn for_lock_screen() -> Option<Self> {
        Self::new().map(|p| Self {
            press_text: true,
            ..p
        })
    }

    /// Move the mouse there and back: wakes the display.
    #[cfg(windows)]
    pub fn nudge(&mut self) {
        for dx in [1, -1] {
            let _ = self.enigo.move_mouse(dx, 0, Coordinate::Rel);
        }
    }

    pub fn play(&mut self, cmd: Cmd) {
        let result = match cmd {
            Cmd::Motion(m) => {
                let mut r = Ok(());
                if m.dx != 0.0 || m.dy != 0.0 {
                    r = self.enigo.move_mouse(
                        m.dx.round() as i32,
                        m.dy.round() as i32,
                        Coordinate::Rel,
                    );
                }
                self.sx += m.scroll_x;
                self.sy += m.scroll_y;
                let (whole_x, whole_y) = (self.sx.trunc(), self.sy.trunc());
                if whole_y != 0.0 {
                    r = r.and(self.enigo.scroll(whole_y as i32, Axis::Vertical));
                    self.sy -= whole_y;
                }
                if whole_x != 0.0 {
                    r = r.and(self.enigo.scroll(whole_x as i32, Axis::Horizontal));
                    self.sx -= whole_x;
                }
                r
            }
            Cmd::Button(b) => {
                let button = match b.button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                };
                let direction = match b.action {
                    ButtonAction::Click => Direction::Click,
                    ButtonAction::Press => Direction::Press,
                    ButtonAction::Release => Direction::Release,
                };
                self.enigo.button(button, direction)
            }
            Cmd::Key(k) => self.key(&k),
            Cmd::MoveTo(x, y) => self.enigo.move_mouse(x, y, Coordinate::Abs),
            Cmd::Drag(points, step) => {
                let mut points = points.into_iter();
                match points.next() {
                    Some((x, y)) => self
                        .enigo
                        .move_mouse(x, y, Coordinate::Abs)
                        .and_then(|()| self.enigo.button(Button::Left, Direction::Press))
                        .and_then(|()| {
                            for (x, y) in points {
                                std::thread::sleep(step);
                                self.enigo.move_mouse(x, y, Coordinate::Abs)?;
                            }
                            Ok(())
                        })
                        .and(self.enigo.button(Button::Left, Direction::Release)),
                    None => Ok(()),
                }
            }
        };
        if let Err(e) = result {
            tracing::debug!(error = %e, "remote input failed");
        }
    }

    fn key(&mut self, k: &KeyInput) -> enigo::InputResult<()> {
        #[cfg(windows)]
        if self.press_text
            && let (None, Some(text)) = (&k.key, &k.text)
            && k.modifiers == pairly_plugins::input::Modifiers::default()
        {
            for c in text.chars() {
                if !press_char(c) {
                    self.enigo.text(c.encode_utf8(&mut [0; 4]))?;
                }
            }
            return Ok(());
        }
        type_key(&mut self.enigo, k)
    }
}

/// Press the key (with Shift, Ctrl or Alt) that writes `c` on the keyboard layout in use;
/// false if none does.
#[cfg(windows)]
fn press_char(c: char) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
        KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_CONTROL,
        VK_MENU, VK_SHIFT, VkKeyScanExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut units = [0; 2];
    let [unit] = *c.encode_utf16(&mut units) else {
        return false;
    };
    // SAFETY: plain calls; the inputs' size is given.
    unsafe {
        let layout = GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None));
        let [key, held] = VkKeyScanExW(unit, layout).to_le_bytes();
        if key == 0xff && held == 0xff {
            return false;
        }
        let input = |key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: key,
                    wScan: MapVirtualKeyExW(u32::from(key.0), MAPVK_VK_TO_VSC, Some(layout)) as u16,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let down = KEYBD_EVENT_FLAGS(0);
        let modifiers = [(1, VK_SHIFT), (2, VK_CONTROL), (4, VK_MENU)];
        let mut inputs = Vec::with_capacity(8);
        for (bit, modifier) in modifiers {
            if held & bit != 0 {
                inputs.push(input(modifier, down));
            }
        }
        let key = VIRTUAL_KEY(u16::from(key));
        inputs.push(input(key, down));
        inputs.push(input(key, KEYEVENTF_KEYUP));
        for (bit, modifier) in modifiers.into_iter().rev() {
            if held & bit != 0 {
                inputs.push(input(modifier, KEYEVENTF_KEYUP));
            }
        }
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) as usize == inputs.len()
    }
}

fn special(key: SpecialKey) -> Key {
    match key {
        SpecialKey::Enter => Key::Return,
        SpecialKey::Backspace => Key::Backspace,
        SpecialKey::Delete => Key::Delete,
        SpecialKey::Tab => Key::Tab,
        SpecialKey::Escape => Key::Escape,
        SpecialKey::Left => Key::LeftArrow,
        SpecialKey::Right => Key::RightArrow,
        SpecialKey::Up => Key::UpArrow,
        SpecialKey::Down => Key::DownArrow,
        SpecialKey::Home => Key::Home,
        SpecialKey::End => Key::End,
        SpecialKey::PageUp => Key::PageUp,
        SpecialKey::PageDown => Key::PageDown,
        SpecialKey::Space => Key::Space,
        SpecialKey::F(n) => match n {
            1 => Key::F1,
            2 => Key::F2,
            3 => Key::F3,
            4 => Key::F4,
            5 => Key::F5,
            6 => Key::F6,
            7 => Key::F7,
            8 => Key::F8,
            9 => Key::F9,
            10 => Key::F10,
            11 => Key::F11,
            _ => Key::F12,
        },
        SpecialKey::VolumeUp => Key::VolumeUp,
        SpecialKey::VolumeDown => Key::VolumeDown,
        SpecialKey::Mute => Key::VolumeMute,
    }
}

/// Text is typed as text (any language); a special key with its modifiers held around it.
fn type_key(enigo: &mut Enigo, k: &KeyInput) -> enigo::InputResult<()> {
    let mods: Vec<Key> = [
        (k.modifiers.ctrl, Key::Control),
        (k.modifiers.alt, Key::Alt),
        (k.modifiers.shift, Key::Shift),
        (k.modifiers.logo, Key::Meta),
    ]
    .into_iter()
    .filter_map(|(on, key)| on.then_some(key))
    .collect();
    for m in &mods {
        enigo.key(*m, Direction::Press)?;
    }
    let result = match (&k.key, &k.text) {
        (Some(key), _) => enigo.key(special(*key), Direction::Click),
        // A shortcut such as Ctrl+C: the letter as a key, not as typed text.
        (None, Some(text)) if !mods.is_empty() && text.chars().count() == 1 => {
            let c = text.chars().next().unwrap_or(' ').to_ascii_lowercase();
            enigo.key(Key::Unicode(c), Direction::Click)
        }
        (None, Some(text)) => enigo.text(text),
        (None, None) => Ok(()),
    };
    for m in mods.iter().rev() {
        let _ = enigo.key(*m, Direction::Release);
    }
    result
}
