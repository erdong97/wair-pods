//! Rune shows every overlay as topmost. Keep the heart window's level independent
//! of the tray and volume overlays, including after a hide/show or input change.
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    System::{SystemInformation::GetLocalTime, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::*,
};

pub const TITLE: &str = "wair-pods heart";

/// Date (YYYYMMDD) and seconds since local midnight, both taken from one clock read.
pub fn local_stamp() -> (u32, u32) {
    let mut s = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: the output is a live SYSTEMTIME.
    unsafe { GetLocalTime(&mut s); }
    (u32::from(s.wYear)*10000 + u32::from(s.wMonth)*100 + u32::from(s.wDay),
     u32::from(s.wHour)*3600 + u32::from(s.wMinute)*60 + u32::from(s.wSecond))
}

unsafe extern "system" fn find(hwnd: HWND, param: LPARAM) -> i32 {
    let mut title = [0u16; 48];
    // SAFETY: current thread only, bounded buffer and synchronous enumeration.
    let n = unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
    if title[..n as usize].iter().copied().eq(TITLE.encode_utf16()) {
        unsafe { *(param as *mut HWND) = hwnd; }
        return 0;
    }
    1
}

fn heart_window() -> HWND {
    let mut found: HWND = std::ptr::null_mut();
    // SAFETY: the callback never escapes this call and only writes a HWND.
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(find), (&raw mut found) as LPARAM); }
    found
}

fn overlaps_foreground(hwnd: HWND) -> bool {
    // SAFETY: handles are queried, not retained. A closed window makes a query fail.
    unsafe {
        let front = GetForegroundWindow();
        if front.is_null() || front == hwnd || GetWindowLongW(front, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0 {
            return false;
        }
        let (mut a, mut b) = (RECT::default(), RECT::default());
        GetWindowRect(hwnd, &mut a) != 0 && GetWindowRect(front, &mut b) != 0
            && a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
    }
}

/// Run on the UI thread. Never move, activate or resize the overlay.
pub fn apply_level(on: bool) {
    let hwnd = heart_window();
    if hwnd.is_null() { return; }
    // SAFETY: only a top-level window belonging to this UI thread is modified.
    unsafe {
        let pinned = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
        if pinned != on || (on && overlaps_foreground(hwnd) && !GetWindow(hwnd, GW_HWNDPREV).is_null()) {
            SetWindowPos(hwnd, if on { HWND_TOPMOST } else { HWND_NOTOPMOST }, 0, 0, 0, 0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
    }
}
