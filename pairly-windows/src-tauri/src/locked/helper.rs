//! The helper: runs as the system in a locked session, started and ended by [`super::service`].
//! Records what's on screen and plays input there, for the app of the user who locked it.

use std::fs::File;
use std::io::{Error, Result};
use std::os::windows::io::FromRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pairly_plugins::screen::Quality;
use windows::Win32::Foundation::{
    ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::{PCWSTR, PWSTR};

use super::client::PIPE_ACCESS;
use super::win::{
    Owned, follow_input_desktop, input_desktop_moved, pipe_name, session_locked, wide,
};
use super::{FRAME, INPUT, MAKE_KEY, MAX_REQUEST, STARTED, STOP, WAIT, WANT_SCREEN};
use super::{rate_in, receive, tell, welcome};
use crate::platform::capture::{self, Event, Size, Wanted};
use crate::platform::input::{Cmd, Player};

pub const ARGUMENT: &str = "--lock-helper";

/// Connections at once: each viewer's screen, and the input.
const MAX_CONNECTIONS: u32 = 8;

pub fn run() -> i32 {
    // Positions in real pixels, as the app uses them.
    // SAFETY: before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut session = 0;
    // SAFETY: an out-parameter.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.is_err() {
        return 1;
    }
    // Only for a locked PC: the service ends this at the unlock, and so does this, in case.
    if !session_locked(session) {
        return 0;
    }
    std::thread::spawn(move || {
        while session_locked(session) {
            std::thread::sleep(Duration::from_millis(250));
        }
        std::process::exit(0);
    });
    match serve(session) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// The user signed in to a session, as a SID string.
fn user(session: u32) -> windows::core::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: out-parameters, a sized and aligned buffer; the string is freed after copying.
    unsafe {
        WTSQueryUserToken(session, &mut token)?;
        let token = Owned(token);
        let mut buffer = [0_u64; 32];
        let mut size = 0;
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            &mut size,
        )?;
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut text)?;
        let sid = text.to_string().unwrap_or_default();
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sid)
    }
}

fn serve(session: u32) -> windows::core::Result<()> {
    // Owned by the system (the app checks that); open to that user alone, without the right to
    // make another end of this pipe and pose as this helper.
    let rules = wide(&format!(
        "O:SYG:SYD:P(A;;GA;;;SY)(A;;0x{PIPE_ACCESS:08x};;;{})",
        user(session)?
    ));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: a zero-terminated string and an out-parameter (kept for the process' life).
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(rules.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
    }
    let security = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let name = wide(&pipe_name(session));
    let mut first = FILE_FLAG_FIRST_PIPE_INSTANCE;
    loop {
        // SAFETY: valid strings and attributes. The first instance fails if another program
        // already has a pipe of this name.
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | first,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_CONNECTIONS,
                256 * 1024,
                64 * 1024,
                0,
                Some(&security),
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            let error = windows::core::Error::from_thread();
            if first != FILE_FLAGS_AND_ATTRIBUTES(0) {
                return Err(error);
            }
            // All connections in use.
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        first = FILE_FLAGS_AND_ATTRIBUTES(0);
        // SAFETY: a new pipe handle, owned by the file from here on.
        let file = unsafe { File::from_raw_handle(pipe.0) };
        // SAFETY: waits for the app; the handle lives in `file`.
        if let Err(e) = unsafe { ConnectNamedPipe(pipe, None) }
            && e.code() != ERROR_PIPE_CONNECTED.to_hresult()
        {
            continue;
        }
        std::thread::spawn(move || {
            let _ = answer(file);
        });
    }
}

fn answer(mut pipe: File) -> Result<()> {
    let (want, quality) = welcome(&mut pipe)?;
    if want == WANT_SCREEN {
        screen(Arc::new(pipe), quality)
    } else {
        input(pipe)
    }
}

/// Send pictures of whatever desktop is on screen until the app says stop or goes away.
fn screen(pipe: Arc<File>, quality: Quality) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let wanted = Arc::new(Wanted::new(quality));
    let mut size = Size::default();
    let mut failures = 0;
    // The screen may have switched itself off after locking.
    wake();
    while !stop.load(Ordering::SeqCst) {
        let (to, flag, wanted) = (pipe.clone(), stop.clone(), wanted.clone());
        let mut told = size;
        // A new thread for each desktop: one that has recorded can't always change desktops.
        let recording = std::thread::spawn(move || {
            follow_input_desktop()?;
            let on_event: capture::OnEvent = Box::new({
                let (flag, wanted) = (flag.clone(), wanted.clone());
                move |event| {
                    let mut pipe = &*to;
                    let started = matches!(event, Event::Started { .. });
                    let answer = match event {
                        Event::Started { width, height } => {
                            let mut size = [0_u8; 8];
                            size[..4].copy_from_slice(&width.to_be_bytes());
                            size[4..].copy_from_slice(&height.to_be_bytes());
                            tell(&mut pipe, STARTED, &size)
                        }
                        Event::Frame { mut data, key } => {
                            data.insert(0, u8::from(key));
                            tell(&mut pipe, FRAME, &data)
                        }
                        Event::Stopped(_) => return false,
                    };
                    let answer = answer.unwrap_or(STOP);
                    if answer == STOP {
                        flag.store(true, Ordering::SeqCst);
                    }
                    // Recording starts unless told to stop; a frame asks for a key frame.
                    if started {
                        return answer != STOP;
                    }
                    if let Some(kbit) = rate_in(answer) {
                        wanted.set_bitrate(kbit);
                    }
                    answer == MAKE_KEY
                }
            });
            capture::record_desktop(&flag, &on_event, &wanted, &mut told)?;
            anyhow::Ok(told)
        });
        match recording.join() {
            Ok(Ok(now)) => (size, failures) = (now, 0),
            // Desktops change while the screen is being unlocked: tried again for a few seconds.
            _ => failures += 1,
        }
        if failures > 30 {
            return Err(Error::other("the lock screen can't be recorded"));
        }
        if stop.load(Ordering::SeqCst) || tell(&mut &*pipe, WAIT, &[])? == STOP {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

/// Nudge the mouse: turns the display back on.
fn wake() {
    let _ = std::thread::spawn(|| {
        if follow_input_desktop().is_ok()
            && let Some(mut player) = Player::for_lock_screen()
        {
            player.nudge();
        }
    })
    .join();
}

fn input(mut pipe: File) -> Result<()> {
    follow_input_desktop().map_err(Error::other)?;
    let mut player = Player::for_lock_screen().ok_or_else(|| Error::other("no input"))?;
    loop {
        let (kind, payload) = receive(&mut pipe, MAX_REQUEST)?;
        if kind != INPUT {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        // Never logged: it may be a password.
        if let Ok(cmd) = serde_json::from_slice::<Cmd>(&payload) {
            if input_desktop_moved() {
                follow_input_desktop().map_err(Error::other)?;
            }
            player.play(cmd);
        }
    }
}
