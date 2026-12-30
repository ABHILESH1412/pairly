//! The app's side: the lock screen's pictures from the helper, and input to it.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use pairly_plugins::screen::Quality;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{
    GetKernelObjectSecurity, GetSecurityDescriptorOwner, IsWellKnownSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

use super::win::{locked, pipe_name};
use super::{
    FRAME, GO_ON, INPUT, MAKE_KEY, MAX_FRAME, NOT_SET_UP, STARTED, STOP, WAIT, WANT_INPUT,
    WANT_SCREEN, access, greet, rate_answer, receive, send,
};
use crate::platform::capture::{End, Event, OnEvent, Size, Wanted};
use crate::platform::input::Cmd;

/// Reading and writing, without the right to make another end of the pipe (which "generic
/// write" includes, and the helper's pipe refuses).
pub const PIPE_ACCESS: u32 = 0x0012_019B;
/// How long after locking (or waking) the helper may take to be there.
const PATIENCE: Duration = Duration::from_secs(8);

/// Whether the system itself made this pipe: another program could have made one with the same
/// name, to read a password typed on it.
fn made_by_the_system(pipe: &File) -> bool {
    let mut buffer = [0_u64; 64];
    let descriptor = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
    let (mut needed, mut owner, mut defaulted) = (0, PSID::default(), Default::default());
    // SAFETY: the buffer is aligned and its size given; `owner` points into it.
    unsafe {
        GetKernelObjectSecurity(
            HANDLE(pipe.as_raw_handle()),
            OWNER_SECURITY_INFORMATION.0,
            Some(descriptor),
            std::mem::size_of_val(&buffer) as u32,
            &mut needed,
        )
        .is_ok()
            && GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted).is_ok()
            && !owner.is_invalid()
            && IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
    }
}

fn connect(want: u8, quality: Option<&Quality>) -> std::io::Result<File> {
    let mut session = 0;
    // SAFETY: an out-parameter.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }?;
    let mut pipe = OpenOptions::new()
        .access_mode(PIPE_ACCESS)
        // Whoever is at the other end may learn who we are, not act as us.
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(pipe_name(session))?;
    if !made_by_the_system(&pipe) {
        tracing::warn!("a program other than Pairly's service answers for the lock screen");
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    greet(&mut pipe, want, quality)?;
    Ok(pipe)
}

/// Pass on the lock screen's pictures until the PC is unlocked, the viewer wants others, or
/// `stop` is set.
pub fn record(
    stop: &AtomicBool,
    on_event: &OnEvent,
    wanted: &Wanted,
    size: &mut Size,
) -> anyhow::Result<End> {
    anyhow::ensure!(access() == "on", NOT_SET_UP);
    let begun = Instant::now();
    let (quality, asked) = wanted.get();
    let mut pipe = loop {
        match connect(WANT_SCREEN, Some(&quality)) {
            Ok(pipe) => break pipe,
            Err(_) if !locked() => return Ok(End::Switch),
            Err(_) if stop.load(Ordering::SeqCst) => return Ok(End::Stopped),
            Err(e) if begun.elapsed() > PATIENCE || e.kind() == std::io::ErrorKind::Other => {
                return Err(e.into());
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let mut pictures = 0_u64;
    // As the helper knows it.
    let mut kbit = quality.kbit;
    loop {
        let (kind, payload) = match receive(&mut pipe, MAX_FRAME) {
            Ok(message) => message,
            // It ends with the lock (which this program may notice a moment later). A helper
            // that ends early is waited for again, unless it never got anywhere.
            Err(e) => {
                std::thread::sleep(Duration::from_millis(400));
                if pictures > 0 || !locked() {
                    return Ok(End::Switch);
                }
                tracing::warn!(error = %e, "no picture of the lock screen");
                anyhow::bail!("this PC's lock screen can't be shown right now");
            }
        };
        let mut answer = GO_ON;
        match (kind, &payload[..]) {
            (STARTED, [w0, w1, w2, w3, h0, h1, h2, h3]) => {
                let width = u32::from_be_bytes([*w0, *w1, *w2, *w3]);
                let height = u32::from_be_bytes([*h0, *h1, *h2, *h3]);
                if !size.agree(width, height, asked, on_event) {
                    answer = STOP;
                }
            }
            (FRAME, [flags, data @ ..]) => {
                pictures += 1;
                let key = flags & 1 != 0;
                let data = data.to_vec();
                let make_key = on_event(Event::Frame { data, key });
                let now = wanted.get().0.kbit;
                if make_key {
                    answer = MAKE_KEY;
                } else if now != kbit {
                    kbit = now;
                    answer = rate_answer(kbit);
                }
            }
            (WAIT, _) => {}
            _ => anyhow::bail!("the lock screen's helper sent something unknown"),
        }
        // Another resolution: from a new recording.
        let changed = wanted.get().1 != asked;
        if changed || stop.load(Ordering::SeqCst) {
            answer = STOP;
        }
        // If it's gone, the next read says so.
        let _ = pipe.write_all(&[answer]);
        if answer == STOP {
            return Ok(if changed { End::Switch } else { End::Stopped });
        }
    }
}

/// Mouse and keyboard for the lock screen.
#[derive(Default)]
pub struct Keys {
    pipe: Option<File>,
    /// Not tried again on every movement.
    failed: Option<Instant>,
}

impl Keys {
    pub fn send(&mut self, cmd: &Cmd) {
        if self
            .failed
            .is_some_and(|at| at.elapsed() < Duration::from_millis(500))
        {
            return;
        }
        let Ok(message) = serde_json::to_vec(cmd) else {
            return;
        };
        // The pipe kept from the last lock is gone: once more on a new one.
        for _ in 0..2 {
            if self.pipe.is_none() {
                self.pipe = connect(WANT_INPUT, None).ok();
            }
            if let Some(pipe) = &mut self.pipe
                && send(pipe, INPUT, &message).is_ok()
            {
                self.failed = None;
                return;
            }
            self.pipe = None;
        }
        self.failed = Some(Instant::now());
    }
}
