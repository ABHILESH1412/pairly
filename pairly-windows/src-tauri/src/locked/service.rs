//! The service: starts [`super::helper`] in a session when it's locked and ends it at the
//! unlock. It listens to nobody but Windows.

use std::collections::HashMap;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, HANDLE, NO_ERROR};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary,
    TokenSessionId,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::RemoteDesktop::{
    WTSGetActiveConsoleSessionId, WTSSESSION_NOTIFICATION,
};
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
    PROCESS_INFORMATION, ResumeThread, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WTS_SESSION_LOCK, WTS_SESSION_LOGOFF, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, PWSTR, Result};

use super::helper;
use super::win::{Owned, session_locked, wide};

pub const NAME: &str = "PairlyLock";
pub const ARGUMENT: &str = "--lock-service";

enum Event {
    Locked(u32),
    Unlocked(u32),
    Stop,
}

static EVENTS: OnceLock<Mutex<Sender<Event>>> = OnceLock::new();

pub fn run() -> i32 {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: a table ending in an empty entry, alive until this returns (when stopped).
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => 0,
        // Started by hand rather than by Windows.
        Err(_) => 1,
    }
}

unsafe extern "system" fn handler(
    control: u32,
    kind: u32,
    data: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u32 {
    let event = match control {
        SERVICE_CONTROL_STOP => Event::Stop,
        SERVICE_CONTROL_SESSIONCHANGE if !data.is_null() => {
            // SAFETY: for this control, Windows passes a WTSSESSION_NOTIFICATION.
            let session = unsafe { (*data.cast::<WTSSESSION_NOTIFICATION>()).dwSessionId };
            match kind {
                WTS_SESSION_LOCK => Event::Locked(session),
                WTS_SESSION_UNLOCK | WTS_SESSION_LOGOFF => Event::Unlocked(session),
                _ => return NO_ERROR.0,
            }
        }
        SERVICE_CONTROL_INTERROGATE => return NO_ERROR.0,
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    };
    if let Some(events) = EVENTS.get() {
        let _ = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send(event);
    }
    NO_ERROR.0
}

unsafe extern "system" fn main(_: u32, _: *mut PWSTR) {
    let (tx, events) = channel();
    let _ = EVENTS.set(Mutex::new(tx));
    let name = wide(NAME);
    // SAFETY: a zero-terminated name and a handler that lives as long as the program.
    let Ok(status) =
        (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(handler), None) })
    else {
        return;
    };
    let say = |state: SERVICE_STATUS_CURRENT_STATE| {
        let accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let now = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            ..Default::default()
        };
        // SAFETY: the handle from above.
        let _ = unsafe { SetServiceStatus(status, &now) };
    };
    say(SERVICE_RUNNING);
    // Dropping a helper's job ends it, also if this service crashes.
    let mut helpers: HashMap<u32, Owned> = HashMap::new();
    let lock = |helpers: &mut HashMap<u32, Owned>, session: u32| {
        helpers.remove(&session);
        if let Ok(job) = start_helper(session) {
            helpers.insert(session, job);
        }
    };
    // Already locked when the service starts.
    // SAFETY: a plain getter.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    if session_locked(console) {
        lock(&mut helpers, console);
    }
    for event in events {
        match event {
            Event::Locked(session) => lock(&mut helpers, session),
            Event::Unlocked(session) => drop(helpers.remove(&session)),
            Event::Stop => break,
        }
    }
    helpers.clear();
    say(SERVICE_STOPPED);
}

/// Start the helper as the system in `session`; the job it runs in.
fn start_helper(session: u32) -> Result<Owned> {
    let exe = std::env::current_exe()
        .map_err(|_| windows::core::Error::from_thread())?
        .display()
        .to_string();
    let path = wide(&exe);
    let mut line = wide(&format!("\"{exe}\" {}", helper::ARGUMENT));
    let mut desktop = wide(r"winsta0\winlogon");
    // SAFETY: valid strings and out-parameters throughout; every handle is closed when dropped.
    // The process starts suspended, so it is in the job before it does anything.
    unsafe {
        let mut own = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
        let own = Owned(own);
        let mut token = HANDLE::default();
        DuplicateTokenEx(
            own.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )?;
        let token = Owned(token);
        SetTokenInformation(
            token.0,
            TokenSessionId,
            (&raw const session).cast(),
            std::mem::size_of::<u32>() as u32,
        )?;

        let job = Owned(CreateJobObjectW(None, PCWSTR::null())?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )?;

        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut started = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            Some(token.0),
            PCWSTR(path.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_SUSPENDED,
            None,
            PCWSTR::null(),
            &startup,
            &mut started,
        )?;
        let (process, thread) = (Owned(started.hProcess), Owned(started.hThread));
        if let Err(e) = AssignProcessToJobObject(job.0, process.0) {
            let _ = windows::Win32::System::Threading::TerminateProcess(process.0, 1);
            return Err(e);
        }
        ResumeThread(thread.0);
        Ok(job)
    }
}
