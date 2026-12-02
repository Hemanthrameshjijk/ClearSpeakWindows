//! ClearSpeak Updater: the Windows service (LocalSystem) that installs the version the admin chose. All the checks are
//! in `clearspeak_app::updater`; this file is only the service plumbing. `clearspeak-updater.exe --once` runs one
//! look at the hand-off folder in a console (for testing, as administrator).

#![cfg_attr(not(test), windows_subsystem = "windows")]

use clearspeak_app::updater;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
/// How often the hand-off folder is looked at.
const EVERY: Duration = Duration::from_secs(20);

fn main() {
    if std::env::args().any(|a| a == "--once") {
        let started = updater::run_once();
        println!("msiexec started: {started}; last result: {:?}", updater::last_outcome());
        return;
    }
    #[cfg(windows)]
    service::dispatch();
}

/// The loop the service runs until Windows asks it to stop.
fn work() {
    updater::finish_previous();
    while !STOP.load(Ordering::Relaxed) {
        if updater::run_once() {
            // msiexec runs on its own; the MSI stops this service while it replaces it.
            sleep_unless_stopped(Duration::from_secs(120));
        }
        sleep_unless_stopped(EVERY);
    }
}

fn sleep_unless_stopped(d: Duration) {
    let end = std::time::Instant::now() + d;
    while !STOP.load(Ordering::Relaxed) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(windows)]
mod service {
    use super::{work, STOP};
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };

    static HANDLE: OnceLock<usize> = OnceLock::new();

    fn set(state: SERVICE_STATUS_CURRENT_STATE) {
        let Some(h) = HANDLE.get() else { return };
        let accept = if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { Default::default() };
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accept,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED { 0 } else { 5000 },
        };
        unsafe {
            let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(*h as *mut _), &st);
        }
    }

    unsafe extern "system" fn handler(control: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
        match control {
            c if c == SERVICE_CONTROL_STOP || c == SERVICE_CONTROL_SHUTDOWN => {
                STOP.store(true, Ordering::Relaxed);
                set(SERVICE_STOP_PENDING);
                0
            }
            c if c == SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
        let name = HSTRING::from(clearspeak_app::updater::SERVICE_NAME);
        let Ok(h) = (unsafe { RegisterServiceCtrlHandlerExW(&name, Some(handler), None) }) else { return };
        let _ = HANDLE.set(h.0 as usize);
        set(SERVICE_START_PENDING);
        set(SERVICE_RUNNING);
        work();
        set(SERVICE_STOPPED);
    }

    pub fn dispatch() {
        let mut name: Vec<u16> = clearspeak_app::updater::SERVICE_NAME.encode_utf16().chain(Some(0)).collect();
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR::null(), lpServiceProc: None },
        ];
        unsafe {
            let _ = StartServiceCtrlDispatcherW(table.as_ptr());
        }
    }
}
