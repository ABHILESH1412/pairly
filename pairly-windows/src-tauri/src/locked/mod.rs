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
//! On the pipe, messages are `[kind u8][length u32 BE][payload]`. The app says hello (see
//! [`greet`]) and the helper answers with its protocol. For the screen, the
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

use pairly_plugins::screen::Quality;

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
/// Answers to a frame above this set the bitrate, in steps of [`RATE_STEP`]. (To a helper from
/// Pairly 1.1.3 they mean "go on".)
const RATE: u8 = 15;
/// In kbit/s.
const RATE_STEP: u32 = 25;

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

/// The app's side of the greeting: `[protocol][want][light]`, and for the screen the wanted
/// [`Quality`] as JSON.
///
/// The helper isn't replaced along with the app. One from Pairly 1.1.3 or older reads no
/// further than `light`: 720p at 1.5 Mbit/s with it, 1080p at 6 without.
fn greet(pipe: &mut (impl Read + Write), want: u8, quality: Option<&Quality>) -> Result<()> {
    let light = quality.is_some_and(|q| q.kbit < 6000);
    let mut hello = vec![PROTOCOL, want, u8::from(light)];
    if let Some(quality) = quality {
        serde_json::to_writer(&mut hello, quality)?;
    }
    send(pipe, HELLO, &hello)?;
    match receive(pipe, MAX_REQUEST)? {
        (HELLO, answer) if answer.first() == Some(&PROTOCOL) => Ok(()),
        _ => Err(Error::other(
            "the service for using this PC while it's locked is from another version: turn it off and on again in Pairly's settings",
        )),
    }
}

/// The helper's side: what the app wants, and how good a picture of the screen.
fn welcome(pipe: &mut (impl Read + Write)) -> Result<(u8, Quality)> {
    let (kind, hello) = receive(pipe, MAX_REQUEST)?;
    if kind != HELLO {
        return Err(ErrorKind::InvalidData.into());
    }
    // Answered whatever the app's version, so that it can tell the user.
    send(pipe, HELLO, &[PROTOCOL])?;
    match &hello[..] {
        [
            PROTOCOL,
            want @ (WANT_SCREEN | WANT_INPUT),
            light,
            quality @ ..,
        ] => {
            let quality = serde_json::from_slice(quality)
                .map(Quality::checked)
                // The app is an older one than this.
                .unwrap_or_else(|_| Quality::new(None, 1080, *light != 0));
            Ok((*want, quality))
        }
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

/// The answer that sets this bitrate.
fn rate_answer(kbit: u32) -> u8 {
    let steps = (kbit / RATE_STEP).max(1);
    RATE.saturating_add(u8::try_from(steps).unwrap_or(u8::MAX))
}

/// The bitrate an answer sets, if any.
fn rate_in(answer: u8) -> Option<u32> {
    (answer > RATE).then(|| u32::from(answer - RATE) * RATE_STEP)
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

    use crate::platform::capture::{End, OnEvent, Size, Wanted};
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

    pub fn record(_: &AtomicBool, _: &OnEvent, _: &Wanted, _: &mut Size) -> anyhow::Result<End> {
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
        let quality = Quality::new(Some(480), 1080, true);
        greet(&mut app, WANT_SCREEN, Some(&quality)).unwrap();
        let mut helper = Pipe::holding(app.written);
        assert_eq!(welcome(&mut helper).unwrap(), (WANT_SCREEN, quality));
        assert_eq!(helper.written, message(HELLO, &[PROTOCOL]));

        let mut app = Pipe::holding(message(HELLO, &[PROTOCOL]));
        greet(&mut app, WANT_INPUT, None).unwrap();
        assert_eq!(
            welcome(&mut Pipe::holding(app.written)).unwrap().0,
            WANT_INPUT
        );
    }

    #[test]
    fn helpers_and_apps_of_1_1_3_still_get_along() {
        // What such a helper reads: the first three bytes.
        let hello = |quality| {
            let mut app = Pipe::holding(message(HELLO, &[PROTOCOL]));
            greet(&mut app, WANT_SCREEN, Some(&quality)).unwrap();
            app.written[5..8].to_vec()
        };
        let sharpest = Quality::new(Some(1080), 1080, false);
        assert_eq!(hello(sharpest), [PROTOCOL, WANT_SCREEN, 0]);
        let internet = Quality::new(Some(1080), 1080, true);
        assert_eq!(hello(internet), [PROTOCOL, WANT_SCREEN, 1]);
        // What such an app sends.
        for (light, short_side) in [(0, 1080), (1, 720)] {
            let hello = message(HELLO, &[PROTOCOL, WANT_SCREEN, light]);
            let (want, quality) = welcome(&mut Pipe::holding(hello)).unwrap();
            assert_eq!((want, quality.short_side), (WANT_SCREEN, short_side));
        }
        // Numbers no recording could work with.
        let mut hello = vec![PROTOCOL, WANT_SCREEN, 0];
        hello.extend(br#"{"long_side":0,"short_side":4000000000,"fps":0,"kbit":0}"#);
        let (_, quality) = welcome(&mut Pipe::holding(message(HELLO, &hello))).unwrap();
        assert_eq!(quality, quality.checked());
    }

    #[test]
    fn an_answer_can_set_the_bitrate() {
        for kbit in [25, 600, 1025, 4000, 6000] {
            assert_eq!(rate_in(rate_answer(kbit)), Some(kbit));
        }
        assert_eq!(rate_in(rate_answer(0)), Some(25));
        assert_eq!(rate_in(rate_answer(619)), Some(600));
        assert_eq!(rate_in(rate_answer(50_000)), Some(6000));
        for other in [GO_ON, MAKE_KEY, STOP] {
            assert_eq!(rate_in(other), None);
        }
    }

    #[test]
    fn another_version_is_refused_on_both_sides_and_said() {
        let mut app = Pipe::holding(message(HELLO, &[PROTOCOL + 1]));
        let error = greet(&mut app, WANT_INPUT, None).unwrap_err();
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
    /// to unlock and the video to go on, changing its resolution before and after locking.
    /// `PAIRLY_TEST_EXE` is the built app.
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
        // The sizes told, and whether each was followed by a key frame.
        let sizes = Arc::new(Mutex::new(Vec::<((u32, u32), Option<bool>)>::new()));
        let quality = |resolution| Quality::new(resolution, 1080, false);
        let wanted = Arc::new(capture::Wanted::new(quality(None)));
        let recording = capture::start(wanted.clone(), {
            let (frames, video, ended) = (frames.clone(), video.clone(), ended.clone());
            let sizes = sizes.clone();
            Box::new(move |event| {
                match event {
                    capture::Event::Started { width, height } => {
                        println!("video {width}x{height}");
                        sizes.lock().unwrap().push(((width, height), None));
                        return true;
                    }
                    capture::Event::Frame { data, key } => {
                        frames.fetch_add(1, Ordering::SeqCst);
                        sizes
                            .lock()
                            .unwrap()
                            .last_mut()
                            .unwrap()
                            .1
                            .get_or_insert(key);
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
        let (_, _, width, height) = recording.monitor();
        let change = |resolution| {
            let told = sizes.lock().unwrap().len();
            recording.change(quality(Some(resolution)));
            let size = quality(Some(resolution)).fit(width, height);
            let sizes = sizes.clone();
            move || {
                let sizes = sizes.lock().unwrap();
                sizes.len() > told && sizes.last() == Some(&(size, Some(true)))
            }
        };
        wait("pictures of the desktop", 15, more(3));
        wait("the desktop in 480p", 5, change(480));
        wait("the desktop in 1080p", 5, change(1080));
        crate::platform::power(pairly_plugins::power::PowerAction::Lock).unwrap();
        wait("lock", 20, locked);
        wait("pictures of the lock screen", 20, more(5));
        wait("the lock screen in 360p", 10, change(360));
        wait("the lock screen in 720p", 10, change(720));
        // The helper makes the same video with fewer bits.
        wanted.set_bitrate(500);
        wait("the lock screen at 500 kbit/s", 10, more(3));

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
