//! Small Windows pieces shared by the app, the service and the helper.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
    GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop,
    UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::{PWSTR, Result};

/// A handle closed when dropped.
pub struct Owned(pub HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: owned by this value, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The pipe of the helper in a session.
pub fn pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\pairly-lock-{session}")
}

/// Whether a session is locked right now.
pub fn session_locked(session: u32) -> bool {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: out-parameters; the buffer is freed below.
    let asked = unsafe {
        WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut buffer, &mut bytes)
    };
    if asked.is_err() || buffer.is_null() {
        return false;
    }
    let locked = bytes as usize >= std::mem::size_of::<WTSINFOEXW>() && {
        // SAFETY: Windows filled in a WTSINFOEXW (checked size), level 1 being its only form.
        let info = unsafe { &*buffer.0.cast::<WTSINFOEXW>() };
        // SAFETY: as above.
        info.Level == 1
            && unsafe { info.Data.WTSInfoExLevel1.SessionFlags } == WTS_SESSIONSTATE_LOCK as i32
    };
    // SAFETY: allocated by the call above.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    locked
}

/// Whether this program's session is locked (looked up at most every 200 ms).
pub fn locked() -> bool {
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match *last {
        Some((at, locked)) if at.elapsed() < Duration::from_millis(200) => locked,
        _ => {
            let now = session_locked(WTS_CURRENT_SESSION);
            *last = Some((Instant::now(), now));
            now
        }
    }
}

/// Everything a desktop allows (GENERIC_ALL).
const ALL: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x1000_0000);

fn input_desktop() -> Result<HDESK> {
    // SAFETY: a plain call; the caller closes the desktop or keeps it for its thread.
    unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, ALL) }
}

/// Whether Windows shows a protected page (an administrator prompt, the password page): this
/// program may not open the desktop it's on.
pub fn protected_page() -> bool {
    // SAFETY: a plain call; the desktop is closed below, used by nobody else.
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(desktop) => {
            // SAFETY: as above.
            let _ = unsafe { CloseDesktop(desktop) };
            false
        }
        Err(_) => true,
    }
}

fn name(desktop: HDESK) -> Option<String> {
    let mut buffer = [0_u16; 128];
    // SAFETY: the buffer's real size in bytes.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            None,
        )
    }
    .ok()?;
    let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

/// Move this thread to the desktop on screen (the helper's threads: the lock screen's picture
/// and its password box are on different ones).
pub fn follow_input_desktop() -> Result<()> {
    let desktop = input_desktop()?;
    // SAFETY: a desktop just opened. It stays open while the thread is on it; the old one is
    // left to the end of the process (closing a desktop that's in use fails).
    unsafe { SetThreadDesktop(desktop) }.inspect_err(|_| {
        // SAFETY: not in use.
        let _ = unsafe { CloseDesktop(desktop) };
    })
}

/// Whether another desktop than this thread's is on screen now.
pub fn input_desktop_moved() -> bool {
    let Ok(desktop) = input_desktop() else {
        return true;
    };
    let now = name(desktop);
    // SAFETY: opened above, used by nobody else.
    let _ = unsafe { CloseDesktop(desktop) };
    // SAFETY: this thread's own desktop (not to be closed).
    let mine = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
        .ok()
        .and_then(name);
    now != mine
}
