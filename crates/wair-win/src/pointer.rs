//! Where the mouse pointer is.

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// The pointer in physical pixels of the virtual screen; `None` while another desktop (the lock
/// screen) has it.
pub fn position() -> Option<(i32, i32)> {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: `p` is a valid POINT for the call to fill.
    (unsafe { GetCursorPos(&mut p) } != 0).then_some((p.x, p.y))
}

/// Only consulted while the non-activating tray card is visible.
pub fn pressed_button() -> Option<Button> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON};
    // SAFETY: queries only the current state of three mouse buttons.
    unsafe {
        if GetAsyncKeyState(VK_LBUTTON.into()) < 0 { Some(Button::Left) }
        else if GetAsyncKeyState(VK_RBUTTON.into()) < 0 || GetAsyncKeyState(VK_MBUTTON.into()) < 0 { Some(Button::Other) }
        else { None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Button { Left, Other }

pub fn outside_window(title: &str, (x, y): (i32, i32)) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{WindowFromPoint, GetWindowThreadProcessId, GetWindowTextW};
    let mut pid = 0;
    let mut name = [0u16; 128];
    // SAFETY: handles are borrowed, both buffers are valid for the calls.
    unsafe {
        let hwnd = WindowFromPoint(POINT { x, y });
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != std::process::id() { return true; }
        let n = GetWindowTextW(hwnd, name.as_mut_ptr(), name.len() as i32);
        n > 0 && !name[..n as usize].iter().copied().eq(title.encode_utf16())
    }
}
