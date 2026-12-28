//! Using this PC while it's locked.
//!
//! Windows shows its lock screen on a protected desktop that ordinary programs can neither see
//! nor type on. So this needs a small Windows service, which the user turns on in Settings
//! (Windows asks for an administrator once). Off, a locked PC can't be shared.
//!
//! - **The service** ([`service`]) runs as the system from Program Files, where only
//!   administrators can change it. All it does is start the helper when a session is locked and
//!   end it when it's unlocked.
//! - **The helper** ([`helper`]) runs only while the session is locked, in that session: it
//!   records the lock screen and plays the mouse and keyboard there. It never runs on an
//!   unlocked PC, so nothing can use it to press "Yes" on an administrator prompt.
//! - **The app** ([`client`]) talks to it over a named pipe that only this user can open, and
//!   first makes sure the system made that pipe: a password may be typed through it.
//!
//! Unlocking takes the PIN or password, as at the PC itself; Pairly doesn't keep it.
//!
//! On the pipe, messages are `[kind u8][length u32 BE][payload]`. The app says hello
//! (`[protocol][want][internet]`) and the helper answers with its protocol. For the screen, the
//! helper then sends [`STARTED`], [`FRAME`]s and [`WAIT`]s, and the app answers each with one
//! byte (go on, make a key frame, or stop): only one side ever talks at a time, as a plain pipe
//! needs. For input, the app sends [`INPUT`]s and the helper says nothing.
#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod client;
#[cfg(windows)]
mod helper;
#[cfg(windows)]
mod install;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod win;

use std::io::{Error, ErrorKind, Read, Result, Write};

#[cfg(windows)]
pub use client::{Keys, record};
#[cfg(windows)]
pub use install::{access, ask};
#[cfg(windows)]
pub use win::{input_desktop_moved, locked, protected_page};

/// Raised when the messages change: an older service then has to be installed again.
const PROTOCOL: u8 = 1;

const HELLO: u8 = 0;
const STARTED: u8 = 1;
const FRAME: u8 = 2;
/// Nothing to show yet; still there.
const WAIT: u8 = 3;
const INPUT: u8 = 4;

const WANT_SCREEN: u8 = 1;
const WANT_INPUT: u8 = 2;

const GO_ON: u8 = 0;
const MAKE_KEY: u8 = 1;
const STOP: u8 = 2;

/// The biggest message taken by the app (a frame) and by the helper (a pasted text).
const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_REQUEST: usize = 256 * 1024;

/// What a viewer is told when this PC is locked and that isn't set up.
pub const NOT_SET_UP: &str = "this PC is locked. To use it while it's locked, turn on \u{201c}Use \
     this PC while it's locked\u{201d} in Pairly's settings on that PC";

fn send(w: &mut impl Write, kind: u8, payload: &[u8]) -> Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| Error::from(ErrorKind::InvalidInput))?;
    // One write a message.
    let mut message = Vec::with_capacity(5 + payload.len());
    message.push(kind);
    message.extend_from_slice(&len.to_be_bytes());
    message.extend_from_slice(payload);
    w.write_all(&message)
}

fn receive(r: &mut impl Read, max: usize) -> Result<(u8, Vec<u8>)> {
    let mut head = [0_u8; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > max {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0_u8; len];
    r.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

/// The app's side of the greeting.
fn greet(pipe: &mut (impl Read + Write), want: u8, internet: bool) -> Result<()> {
    send(pipe, HELLO, &[PROTOCOL, want, u8::from(internet)])?;
    match receive(pipe, MAX_REQUEST)? {
        (HELLO, answer) if answer.first() == Some(&PROTOCOL) => Ok(()),
        _ => Err(Error::other(
            "the service for using this PC while it's locked is from another version: turn it off and on again in Pairly's settings",
        )),
    }
}

/// The helper's side: what the app wants, and whether its viewer is on the internet relay.
fn welcome(pipe: &mut (impl Read + Write)) -> Result<(u8, bool)> {
    let (kind, hello) = receive(pipe, MAX_REQUEST)?;
    if kind != HELLO {
        return Err(ErrorKind::InvalidData.into());
    }
    // Answered whatever the app's version, so that it can tell the user.
    send(pipe, HELLO, &[PROTOCOL])?;
    match hello[..] {
        [PROTOCOL, want @ (WANT_SCREEN | WANT_INPUT), internet, ..] => Ok((want, internet != 0)),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

/// Send one message of the screen and read the app's answer.
fn tell(pipe: &mut (impl Read + Write), kind: u8, payload: &[u8]) -> Result<u8> {
    send(pipe, kind, payload)?;
    let mut answer = [STOP];
    pipe.read_exact(&mut answer)?;
    Ok(answer[0])
}

/// The hidden ways this program is started (see above); None: as the app.
pub fn special_start() -> Option<i32> {
    #[cfg(windows)]
    {
        match std::env::args().nth(1)?.as_str() {
            install::INSTALL => Some(install::finish(install::install())),
            install::REMOVE => Some(install::finish(install::remove())),
            service::ARGUMENT => Some(service::run()),
            helper::ARGUMENT => Some(helper::run()),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    None
}

#[cfg(not(windows))]
mod elsewhere {
    //! Only Windows has this; the rest keeps the app building on other systems.
    use std::sync::atomic::AtomicBool;

    use crate::platform::capture::{End, OnEvent, Size};
    use crate::platform::input::Cmd;

    pub fn locked() -> bool {
        false
    }

    pub fn protected_page() -> bool {
        false
    }

    pub fn access() -> &'static str {
        "off"
    }

    pub fn ask(_on: bool) -> Result<(), String> {
        Err("this is built for Windows".into())
    }

    pub fn record(_: &AtomicBool, _: &OnEvent, _: bool, _: &mut Size) -> anyhow::Result<End> {
        anyhow::bail!("this is built for Windows")
    }

    #[derive(Default)]
    pub struct Keys;

    impl Keys {
        pub fn send(&mut self, _cmd: &Cmd) {}
    }
}
#[cfg(not(windows))]
pub use elsewhere::{Keys, access, ask, locked, protected_page, record};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Both directions of a pipe, in memory.
    struct Pipe {
        read: std::io::Cursor<Vec<u8>>,
        written: Vec<u8>,
    }

    impl Pipe {
        fn holding(read: Vec<u8>) -> Self {
            Self {
                read: std::io::Cursor::new(read),
                written: Vec::new(),
            }
        }
    }

    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
            self.read.read(buf)
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> Result<usize> {
            self.written.write(buf)
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        send(&mut out, kind, payload).unwrap();
        out
    }

    #[test]
    fn both_sides_greet_each_other() {
        let mut app = Pipe::holding(message(HELLO, &[PROTOCOL]));
        greet(&mut app, WANT_SCREEN, true).unwrap();
        let mut helper = Pipe::holding(app.written);
        assert_eq!(welcome(&mut helper).unwrap(), (WANT_SCREEN, true));
        assert_eq!(helper.written, message(HELLO, &[PROTOCOL]));
    }

    #[test]
    fn another_version_is_refused_on_both_sides_and_said() {
        let mut app = Pipe::holding(message(HELLO, &[PROTOCOL + 1]));
        let error = greet(&mut app, WANT_INPUT, false).unwrap_err();
        assert!(error.to_string().contains("another version"));
        // The helper still answers an app of another version, then hangs up.
        let mut helper = Pipe::holding(message(HELLO, &[PROTOCOL + 1, WANT_INPUT, 0]));
        assert!(welcome(&mut helper).is_err());
        assert_eq!(helper.written, message(HELLO, &[PROTOCOL]));
    }

    #[test]
    fn nonsense_is_refused() {
        for (kind, payload) in [
            (HELLO, vec![]),
            (HELLO, vec![PROTOCOL, 9, 0]),
            (FRAME, vec![PROTOCOL, WANT_SCREEN, 0]),
        ] {
            assert!(welcome(&mut Pipe::holding(message(kind, &payload))).is_err());
        }
        // A length beyond the limit isn't believed (nothing is set aside for it).
        let huge = [INPUT, 0xff, 0xff, 0xff, 0xff];
        assert!(receive(&mut &huge[..], MAX_REQUEST).is_err());
    }

    #[test]
    fn each_picture_gets_an_answer() {
        let mut pipe = Pipe::holding(vec![MAKE_KEY]);
        assert_eq!(tell(&mut pipe, FRAME, b"abc").unwrap(), MAKE_KEY);
        assert_eq!(pipe.written, message(FRAME, b"abc"));
        // The app went away.
        assert!(tell(&mut Pipe::holding(vec![]), WAIT, &[]).is_err());
    }

    /// On a real Windows, as an administrator: installs the service, locks this session, watches
    /// the lock screen, types this user's password (`PAIRLY_TEST_PASSWORD`) and expects the PC
    /// to unlock and the video to go on. `PAIRLY_TEST_EXE` is the built app.
    #[cfg(windows)]
    #[test]
    #[ignore = "locks this PC"]
    fn a_locked_pc_is_seen_and_unlocked() {
        use crate::platform::capture;
        use crate::platform::input::RemoteInput;
        use pairly_plugins::input::{KeyInput, Modifiers, SpecialKey};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        fn wait(what: &str, seconds: u64, f: impl Fn() -> bool) {
            let begun = Instant::now();
            while !f() {
                assert!(begun.elapsed() < Duration::from_secs(seconds), "no {what}");
                std::thread::sleep(Duration::from_millis(100));
            }
            println!("{what}: after {:.1} s", begun.elapsed().as_secs_f32());
        }
        let exe = std::env::var("PAIRLY_TEST_EXE").unwrap();
        let app = |argument: &str| {
            let status = std::process::Command::new(&exe).arg(argument).status();
            assert!(status.unwrap().success(), "{argument} failed");
        };
        app("--lock-install");
        assert_eq!(access(), "on");
        // Nothing to talk to on an unlocked PC.
        assert!(!locked());
        assert!(std::fs::metadata(r"\\.\pipe\pairly-lock-1").is_err());

        let frames = Arc::new(AtomicUsize::new(0));
        let video = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(Mutex::new(None));
        let recording = capture::start(false, {
            let (frames, video, ended) = (frames.clone(), video.clone(), ended.clone());
            Box::new(move |event| {
                match event {
                    capture::Event::Started { width, height } => {
                        println!("video {width}x{height}");
                        return true;
                    }
                    capture::Event::Frame { data, .. } => {
                        frames.fetch_add(1, Ordering::SeqCst);
                        video.lock().unwrap().extend(data);
                    }
                    capture::Event::Stopped(why) => *ended.lock().unwrap() = Some(why),
                }
                false
            })
        })
        .unwrap();
        let more = |n: usize| {
            let from = frames.load(Ordering::SeqCst);
            let (frames, ended) = (frames.clone(), ended.clone());
            move || {
                assert_eq!(*ended.lock().unwrap(), None, "the sharing ended");
                frames.load(Ordering::SeqCst) >= from + n
            }
        };
        wait("pictures of the desktop", 15, more(3));
        crate::platform::power(pairly_plugins::power::PowerAction::Lock).unwrap();
        wait("lock", 20, locked);
        wait("pictures of the lock screen", 20, more(5));

        let input = RemoteInput::new();
        let key = |key| {
            input.key(KeyInput {
                text: None,
                key: Some(key),
                modifiers: Modifiers::default(),
            });
        };
        // Lift the curtain: the password page is on another desktop than the clock.
        key(SpecialKey::Space);
        std::thread::sleep(Duration::from_secs(4));
        wait("pictures of the password page", 15, more(3));
        input.key(KeyInput {
            text: Some(std::env::var("PAIRLY_TEST_PASSWORD").unwrap()),
            key: None,
            modifiers: Modifiers::default(),
        });
        std::thread::sleep(Duration::from_secs(1));
        key(SpecialKey::Enter);
        let begun = Instant::now();
        while locked() && begun.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let unlocked = !locked();
        if let Ok(path) = std::env::var("PAIRLY_TEST_VIDEO") {
            std::fs::write(path, &*video.lock().unwrap()).unwrap();
        }
        if unlocked {
            wait("pictures of the desktop again", 15, more(3));
        }
        recording.stop();
        app("--lock-remove");
        assert_eq!(access(), "off");
        assert!(unlocked, "the password didn't unlock it");
    }
}
