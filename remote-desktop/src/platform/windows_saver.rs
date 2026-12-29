//! Reads the state of the Windows screen saver and asks an unprotected one to end.
//!
//! A saver ends when its window gets `WM_CLOSE`, which is what `DefScreenSaverProc` sends itself
//! on user activity. Messages reach only windows on the sender's own desktop, and Windows can run
//! a saver on a desktop of its own, so the sending thread joins that desktop first.
//! <https://learn.microsoft.com/windows/win32/api/scrnsave/nf-scrnsave-defscreensaverproc>
//! <https://learn.microsoft.com/windows/win32/winstation/desktops>

use crate::screen_saver::{
    classify_running, is_saver_desktop, pick_saver_windows, SaverDesktop, SaverWindow, ScreenSaverState,
};
use std::ffi::c_void;
use std::mem::{size_of, size_of_val};
use std::ptr;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, LPARAM, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
    WTS_SESSIONSTATE_UNLOCK,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, EnumDesktopWindows, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
    SystemParametersInfoW, SPI_GETSCREENSAVERRUNNING, SPI_GETSCREENSAVESECURE,
    SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_CLOSE,
};

pub(super) fn system_flag(action: SYSTEM_PARAMETERS_INFO_ACTION) -> Option<bool> {
    let mut value = BOOL(0);
    unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some((&mut value as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(value.as_bool())
}

pub(super) fn session_locked() -> Option<bool> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    }
    .ok()?;
    if buffer.is_null() {
        return None;
    }
    let flags = if bytes as usize >= size_of::<WTSINFOEXW>() {
        let info = unsafe { ptr::read_unaligned(buffer.0 as *const WTSINFOEXW) };
        (info.Level == 1).then(|| unsafe { info.Data.WTSInfoExLevel1.SessionFlags } as u32)
    } else {
        None
    };
    unsafe { WTSFreeMemory(buffer.0 as *mut c_void) };
    match flags {
        Some(WTS_SESSIONSTATE_LOCK) => Some(true),
        Some(WTS_SESSIONSTATE_UNLOCK) => Some(false),
        _ => None,
    }
}

pub fn screen_saver_state() -> ScreenSaverState {
    if system_flag(SPI_GETSCREENSAVERRUNNING) != Some(true) {
        return ScreenSaverState::NotRunning;
    }
    classify_running(system_flag(SPI_GETSCREENSAVESECURE), session_locked())
}

pub(super) fn program_of(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    let read = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(process) };
    read.ok()?;
    Some(String::from_utf16_lossy(&path[..len as usize]))
}

fn fills_monitor(hwnd: HWND) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let screen = info.rcMonitor;
    rect.left <= screen.left
        && rect.top <= screen.top
        && rect.right >= screen.right
        && rect.bottom >= screen.bottom
}

unsafe extern "system" fn collect_window(hwnd: HWND, found: LPARAM) -> BOOL {
    let found = &mut *(found.0 as *mut Vec<HWND>);
    found.push(hwnd);
    TRUE
}

/// Posts `WM_CLOSE` to the saver's windows on `handle`, which must be the thread's own desktop.
/// Returns how many windows took it.
fn close_on_desktop(desktop: SaverDesktop, handle: HDESK) -> usize {
    let mut found: Vec<HWND> = Vec::new();
    // An empty desktop reports a failure as well, and leaves `found` empty.
    let _ = unsafe {
        EnumDesktopWindows(
            handle,
            Some(collect_window),
            LPARAM(&mut found as *mut Vec<HWND> as isize),
        )
    };
    let windows: Vec<SaverWindow<HWND>> = found
        .into_iter()
        .filter_map(|hwnd| {
            let program = program_of(hwnd)?;
            let mut class = [0u16; 256];
            let len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
            Some(SaverWindow {
                id: hwnd,
                program,
                class_name: String::from_utf16_lossy(&class[..len]),
                visible: unsafe { IsWindowVisible(hwnd) }.as_bool(),
                fills_monitor: fills_monitor(hwnd),
            })
        })
        .collect();
    let picked = pick_saver_windows(desktop, &windows);
    // The session can lock, or the saver end, while the windows are looked up.
    if screen_saver_state() != ScreenSaverState::Unprotected {
        return 0;
    }
    picked
        .into_iter()
        .filter(|hwnd| unsafe { PostMessageW(*hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok())
        .count()
}

fn desktop_name(desktop: HDESK) -> String {
    let mut name = [0u16; 64];
    let read = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    if read.is_err() {
        return String::new();
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16_lossy(&name[..len])
}

fn close_on_both_desktops() {
    let Ok(own) = (unsafe { GetThreadDesktop(GetCurrentThreadId()) }) else {
        return;
    };
    let mut asked = close_on_desktop(SaverDesktop::Default, own);

    // The desktop on screen. Windows refuses to open the sign-in desktop here.
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0);
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) } {
        Ok(shown) => {
            if is_saver_desktop(&desktop_name(shown)) {
                match unsafe { SetThreadDesktop(shown) } {
                    Ok(()) => {
                        asked += close_on_desktop(SaverDesktop::ScreenSaver, shown);
                        let _ = unsafe { SetThreadDesktop(own) };
                    }
                    Err(err) => {
                        eprintln!("[yuyu-remote-desktop] screen saver desktop not joined: {err}");
                    }
                }
            }
            let _ = unsafe { CloseDesktop(shown) };
        }
        Err(err) => {
            eprintln!("[yuyu-remote-desktop] shown desktop not opened: {err}");
        }
    }
    eprintln!("[yuyu-remote-desktop] asked {asked} screen saver window(s) to close");
}

pub fn close_screen_saver() {
    if screen_saver_state() != ScreenSaverState::Unprotected {
        return;
    }
    // Only a thread that never had a window can join another desktop.
    let closer = std::thread::Builder::new()
        .name("yuyu-rd-saver".into())
        .spawn(close_on_both_desktops);
    if let Ok(closer) = closer {
        let _ = closer.join();
    }
}
