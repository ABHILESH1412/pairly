//! Turning it on and off: the service is installed (or removed) by this program run again as
//! an administrator, which Windows asks the user about.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    ERROR_CANCELLED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, HANDLE,
    WAIT_OBJECT_0,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONTROL_STOP,
    SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, SHGetKnownFolderPath, ShellExecuteExW,
};
use windows::core::PCWSTR;

use super::service;
use super::win::{Owned, wide};

pub const INSTALL: &str = "--lock-install";
pub const REMOVE: &str = "--lock-remove";
const DISPLAY_NAME: &str = "Pairly: use this PC while it's locked";

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: owned by this value, closed once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> windows::core::Result<Handle> {
    // SAFETY: this computer's own service manager.
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Handle)
}

/// The service, or None if it isn't installed.
fn open(manager: &Handle, access: u32) -> windows::core::Result<Option<Handle>> {
    let name = wide(service::NAME);
    // SAFETY: a zero-terminated name.
    match unsafe { OpenServiceW(manager.0, PCWSTR(name.as_ptr()), access) } {
        Ok(s) => Ok(Some(Handle(s))),
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
        Err(e) => Err(e),
    }
}

fn state(service: &Handle) -> windows::core::Result<SERVICE_STATUS_CURRENT_STATE> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: an out-parameter.
    unsafe { QueryServiceStatus(service.0, &mut status) }?;
    Ok(status.dwCurrentState)
}

/// "on", "off" (not installed) or "stopped" (installed, but not running).
pub fn access() -> &'static str {
    let running = manager(SC_MANAGER_CONNECT)
        .and_then(|m| open(&m, SERVICE_QUERY_STATUS))
        .and_then(|s| s.map(|s| state(&s)).transpose());
    match running {
        Ok(Some(SERVICE_RUNNING)) => "on",
        Ok(None) | Err(_) => "off",
        Ok(Some(_)) => "stopped",
    }
}

/// Turn it on or off: Windows asks for an administrator, then this waits for the result.
pub fn ask(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let file = wide(&exe.display().to_string());
    let verb = wide("runas");
    let arguments = wide(if on { INSTALL } else { REMOVE });
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        ..Default::default()
    };
    // SAFETY: strings alive through the call; the process handle is closed when dropped.
    let code = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                "This needs an administrator's approval".into()
            } else {
                e.message()
            });
        }
        if info.hProcess == HANDLE::default() {
            return Err("Windows didn't start it".into());
        }
        let process = Owned(info.hProcess);
        let mut code = 1;
        if WaitForSingleObject(process.0, INFINITE) == WAIT_OBJECT_0 {
            let _ = GetExitCodeProcess(process.0, &mut code);
        }
        code
    };
    match code {
        0 => Ok(()),
        code => Err(format!(
            "Windows couldn't {} the service (error {code})",
            if on { "install" } else { "remove" }
        )),
    }
}

/// The exit code for how it went: Windows' own error number where there is one.
pub fn finish(result: Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "the service wasn't changed");
            e.chain()
                .find_map(|e| {
                    e.downcast_ref::<windows::core::Error>()
                        .map(|e| e.code().0 & 0xffff)
                        .or_else(|| e.downcast_ref::<std::io::Error>()?.raw_os_error())
                })
                .filter(|code| *code != 0)
                .unwrap_or(1)
        }
    }
}

/// Where only administrators can write: a service must not run a program its user could swap.
fn folder() -> Result<PathBuf> {
    // SAFETY: the returned string is copied, then freed as documented.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None)?;
        let folder = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(folder?).join("Pairly"))
    }
}

const PROGRAM: &str = "pairly-lock.exe";

fn stop(service: &Handle) -> Result<()> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: an out-parameter; fails if it isn't running, which is fine.
    let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
    wait(service, SERVICE_STOPPED).context("the service didn't stop")
}

fn wait(service: &Handle, wanted: SERVICE_STATUS_CURRENT_STATE) -> Result<()> {
    let begun = Instant::now();
    while state(service)? != wanted {
        if begun.elapsed() > Duration::from_secs(10) {
            bail!("it took too long");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Do it again for a few seconds: a program that just ended is still in use for a moment.
fn patiently<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let begun = Instant::now();
    loop {
        match f() {
            Err(_) if begun.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

/// As an administrator: copy this program to Program Files and run it as a service.
pub fn install() -> Result<()> {
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let existing = open(&manager, SERVICE_ALL_ACCESS)?;
    if let Some(service) = &existing {
        stop(service)?;
    }
    let folder = folder()?;
    std::fs::create_dir_all(&folder)?;
    let program = folder.join(PROGRAM);
    let this = std::env::current_exe()?;
    patiently(|| std::fs::copy(&this, &program)).context("couldn't copy the program")?;
    // Quoted: "C:\Program Files\…" would otherwise also mean "C:\Program.exe".
    let line = wide(&format!("\"{}\" {}", program.display(), service::ARGUMENT));
    let (name, shown) = (wide(service::NAME), wide(DISPLAY_NAME));
    let null = PCWSTR::null();
    let service = match existing {
        // SAFETY: valid strings; null leaves a setting as it is.
        Some(service) => unsafe {
            ChangeServiceConfigW(
                service.0,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(line.as_ptr()),
                null,
                None,
                null,
                null,
                null,
                PCWSTR(shown.as_ptr()),
            )?;
            service
        },
        // SAFETY: valid strings; null for the account means the system.
        None => Handle(unsafe {
            CreateServiceW(
                manager.0,
                PCWSTR(name.as_ptr()),
                PCWSTR(shown.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(line.as_ptr()),
                null,
                None,
                null,
                null,
                null,
            )?
        }),
    };
    // SAFETY: a service handle with every right.
    match unsafe { StartServiceW(service.0, None) } {
        Err(e) if e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => return Err(e.into()),
        _ => {}
    }
    wait(&service, SERVICE_RUNNING).context("the service didn't start")
}

/// As an administrator: remove all of it.
pub fn remove() -> Result<()> {
    if let Some(service) = open(&manager(SC_MANAGER_CONNECT)?, SERVICE_ALL_ACCESS)? {
        let stopped = stop(&service);
        // SAFETY: a service handle with every right.
        unsafe { DeleteService(service.0) }?;
        stopped?;
    }
    let folder = folder()?;
    let program = folder.join(PROGRAM);
    if program.exists() {
        patiently(|| std::fs::remove_file(&program)).context("couldn't delete the program")?;
    }
    // Only if nothing else is in it.
    let _ = std::fs::remove_dir(&folder);
    Ok(())
}
