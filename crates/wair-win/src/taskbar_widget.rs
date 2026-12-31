//! A strip window embedded in the Windows taskbar, left of the notification
//! area, showing what the app renders into it (device battery levels).
//!
//! The approach follows the one BatteryHub (ferloom, GPL-3.0) uses for its
//! taskbar widget: a layered `WS_CHILD` window parented to `Shell_TrayWnd`,
//! positioned against `TrayNotifyWnd`'s left edge, repainted with
//! `UpdateLayeredWindow`. The app owns all drawing (it hands over a
//! premultiplied BGRA frame plus clickable regions with tooltip text); this
//! module owns the window, its placement, hover tooltips and recovery when
//! Explorer restarts (the `TaskbarCreated` broadcast, plus a slow timer that
//! re-checks the parent and position, which also follows the notification
//! area growing or shrinking and the taskbar moving).
//!
//! Main monitor only: secondary taskbars (`Shell_SecondaryTrayWnd`) get no
//! strip. A vertical taskbar gets a best-effort placement above the
//! notification area.

use std::ffi::c_void;
use std::sync::mpsc::{Receiver, Sender, channel};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::UI::Controls::{WM_MOUSEHOVER, WM_MOUSELEAVE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DIB_RGB_COLORS,
    DT_CALCRECT, DT_LEFT, DT_NOPREFIX, DT_TOP, DeleteDC, DeleteObject, DrawTextW, FillRect,
    GetDC, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, FindWindowW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, GetWindowRect, HWND_TOP,
    IsWindow, KillTimer, MSG, PostMessageW, RegisterClassExW, RegisterWindowMessageW, SW_HIDE,
    SW_SHOWNOACTIVATE, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WM_DESTROY, WM_LBUTTONUP, WM_MOUSEMOVE, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::wide;

/// One clickable slice of the frame, with the tooltip shown while hovering it.
#[derive(Clone, Debug)]
pub struct Region {
    pub x0: i32,
    pub x1: i32,
    pub tooltip: String,
}

/// One rendered strip: premultiplied BGRA pixels, top row first.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub regions: Vec<Region>,
    /// Horizontal shift from the default spot, in DIPs (positive = right, towards the
    /// notification area; on a vertical bar it shifts along the bar instead). Placement
    /// clamps the strip inside the bar, so it can never leave the screen.
    pub offset_x: i32,
    /// Tooltip colours as 0xRRGGBB, picked by the app for the taskbar theme.
    pub tooltip_bg: u32,
    pub tooltip_fg: u32,
}

enum Msg {
    Show(Frame),
    Hide,
}

/// The taskbar's height in physical pixels and its DPI, for rendering a frame
/// that fits. `None` while Explorer (and so the taskbar) is not up.
pub fn taskbar_metrics() -> Option<(i32, u32)> {
    // SAFETY: plain window lookups; the strings are static and NUL-terminated.
    unsafe {
        let bar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
        if bar.is_null() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(bar, &mut r) == 0 {
            return None;
        }
        let dpi = GetDpiForWindow(bar);
        Some(((r.bottom - r.top).max(1), if dpi == 0 { 96 } else { dpi }))
    }
}

/// Handle to the widget thread. Dropping it does not stop the widget (it is
/// resident for the app's life, like the tray icon).
pub struct TaskbarWidget {
    tx: Sender<Msg>,
    hwnd: HWND,
}

impl TaskbarWidget {
    /// Shows (or replaces) the strip with this frame.
    pub fn show(&self, frame: Frame) {
        if self.tx.send(Msg::Show(frame)).is_ok() {
            self.wake();
        }
    }

    /// Hides the strip (no devices to show); it takes no space while hidden.
    pub fn hide(&self) {
        if self.tx.send(Msg::Hide).is_ok() {
            self.wake();
        }
    }

    fn wake(&self) {
        // SAFETY: posting to our own window; a stale handle just fails.
        unsafe {
            PostMessageW(self.hwnd, WM_APP_WAKE, 0, 0);
        }
    }
}

// SAFETY: the handle is only used to post messages, which Windows allows from
// any thread.
unsafe impl Send for TaskbarWidget {}
unsafe impl Sync for TaskbarWidget {}

const WM_APP_WAKE: u32 = 0x8000 + 41; // WM_APP + 41
const TIMER_ID: usize = 1;
const CLASS: &str = "WairPodsBatteryStrip";
const TOOLTIP_CLASS: &str = "WairPodsBatteryTooltip";

/// Starts the widget thread. `on_click` runs on that thread when the strip is
/// clicked; it must be cheap and thread-safe (opening the app window is).
pub fn spawn(on_click: impl Fn() + Send + 'static) -> Option<TaskbarWidget> {
    let (tx, rx) = channel::<Msg>();
    let (hwnd_tx, hwnd_rx) = channel::<isize>();
    let spawned = std::thread::Builder::new().name("wair-taskbar-widget".into()).spawn(move || {
        run(rx, hwnd_tx, Box::new(on_click));
    });
    if let Err(e) = spawned {
        log::warn!("taskbar widget thread not started: {e}");
        return None;
    }
    match hwnd_rx.recv() {
        Ok(h) if h != 0 => Some(TaskbarWidget { tx, hwnd: h as HWND }),
        _ => None,
    }
}

struct State {
    rx: Receiver<Msg>,
    on_click: Box<dyn Fn() + Send>,
    frame: Option<Frame>,
    bar: HWND,
    hwnd: HWND,
    tooltip: HWND,
    hover_region: Option<usize>,
    taskbar_created: u32,
}

fn run(rx: Receiver<Msg>, hwnd_tx: Sender<isize>, on_click: Box<dyn Fn() + Send>) {
    // SAFETY: this thread owns every window it creates and pumps their
    // messages; `state` outlives the loop and is only touched here (the
    // window procedure reaches it through GWLP_USERDATA on this thread).
    unsafe {
        register_class(CLASS);
        register_class(TOOLTIP_CLASS);
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let mut state = Box::new(State {
            rx,
            on_click,
            frame: None,
            bar: std::ptr::null_mut(),
            hwnd: std::ptr::null_mut(),
            tooltip: std::ptr::null_mut(),
            hover_region: None,
            taskbar_created,
        });
        state.ensure_window();
        let _ = hwnd_tx.send(state.hwnd as isize);
        if !state.hwnd.is_null() {
            SetTimer(state.hwnd, TIMER_ID, 2000, None);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn register_class(name: &str) {
    // SAFETY: the class name strings are leaked on purpose (registered once
    // for the process); the procedure is a plain fn.
    unsafe {
        let name = wide(name);
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&class);
        std::mem::forget(name);
    }
}

impl State {
    /// Creates the strip as a child of the current taskbar if it does not
    /// exist (or Explorer took the old one with it).
    fn ensure_window(&mut self) {
        // SAFETY: window lookups and creation on the owning thread.
        unsafe {
            let bar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
            if bar.is_null() {
                return;
            }
            if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 && self.bar == bar {
                return;
            }
            if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
            self.bar = bar;
            let hinst = GetModuleHandleW(std::ptr::null());
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE,
                wide(CLASS).as_ptr(),
                wide("").as_ptr(),
                WS_CHILD | WS_CLIPSIBLINGS,
                0,
                0,
                1,
                1,
                bar,
                std::ptr::null_mut(),
                hinst,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                log::warn!("taskbar strip window not created");
                return;
            }
            self.hwnd = hwnd;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, self as *mut State as isize);
            SetTimer(hwnd, TIMER_ID, 2000, None);
            self.place_and_paint();
        }
    }

    /// Positions the strip left of the notification area and paints the frame.
    fn place_and_paint(&mut self) {
        let Some(frame) = self.frame.clone() else {
            // SAFETY: hiding our own window.
            unsafe {
                if !self.hwnd.is_null() {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            return;
        };
        // SAFETY: rect lookups and layered-window update on the owning thread;
        // the DIB section is created, painted from `frame` and freed here.
        unsafe {
            if self.hwnd.is_null() || IsWindow(self.hwnd) == 0 {
                self.ensure_window();
                if self.hwnd.is_null() {
                    return;
                }
            }
            let mut bar = RECT::default();
            if GetWindowRect(self.bar, &mut bar) == 0 {
                return;
            }
            let (bar_w, bar_h) = (bar.right - bar.left, bar.bottom - bar.top);
            let notify = FindWindowExW(
                self.bar,
                std::ptr::null_mut(),
                wide("TrayNotifyWnd").as_ptr(),
                std::ptr::null(),
            );
            let mut anchor = RECT { left: bar.right, top: bar.top, right: bar.right, bottom: bar.bottom };
            if !notify.is_null() {
                GetWindowRect(notify, &mut anchor);
            }
            let (w, h) = (frame.width as i32, frame.height as i32);
            let dpi = GetDpiForWindow(self.bar);
            let dpi = if dpi == 0 { 96 } else { dpi } as i32;
            // A small gap from the notification area by default; the user's
            // offset (DIPs) shifts from there, clamped inside the bar so the
            // strip stays reachable whatever the setting.
            let gap = 4 * dpi / 96;
            let shift = frame.offset_x * dpi / 96;
            let (x, y) = if bar_w >= bar_h {
                // Horizontal taskbar: right-aligned against the notification
                // area, vertically centred in the bar.
                let x = (anchor.left - bar.left - gap - w + shift).clamp(0, (bar_w - w).max(0));
                (x, ((bar_h - h) / 2).max(0))
            } else {
                // Vertical taskbar: above the notification area, centred;
                // the offset shifts along the bar.
                let y = (anchor.top - bar.top - gap - h + shift).clamp(0, (bar_h - h).max(0));
                (((bar_w - w) / 2).max(0), y)
            };
            SetWindowPos(self.hwnd, HWND_TOP, x, y, w, h, 0x0010 /* SWP_NOACTIVATE */);
            paint_layered(self.hwnd, &frame);
            ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Show(frame) => self.frame = Some(frame),
                Msg::Hide => self.frame = None,
            }
        }
        self.place_and_paint();
    }

    fn show_tooltip(&mut self, region: usize) {
        let Some(frame) = &self.frame else { return };
        let Some(r) = frame.regions.get(region) else { return };
        let text = r.tooltip.clone();
        let (bg, fg) = (frame.tooltip_bg, frame.tooltip_fg);
        // SAFETY: tooltip window created/painted on the owning thread.
        unsafe {
            if self.tooltip.is_null() || IsWindow(self.tooltip) == 0 {
                let hinst = GetModuleHandleW(std::ptr::null());
                self.tooltip = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    wide(TOOLTIP_CLASS).as_ptr(),
                    wide("").as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                );
                if self.tooltip.is_null() {
                    return;
                }
            }
            let dpi = GetDpiForWindow(self.bar);
            let dpi = if dpi == 0 { 96 } else { dpi } as i32;
            let (tw, th, pixels) = render_tooltip(&text, bg, fg, dpi);
            if tw == 0 {
                return;
            }
            // Above the strip, aligned to the hovered region's centre,
            // clamped to the strip's span.
            let mut strip = RECT::default();
            GetWindowRect(self.hwnd, &mut strip);
            let centre = strip.left + (r.x0 + r.x1) / 2;
            let x = (centre - tw / 2).clamp(strip.left - tw / 3, strip.right - tw * 2 / 3);
            let y = strip.top - th - 6 * dpi / 96;
            let tip = Frame { width: tw as u32, height: th as u32, bgra: pixels, regions: Vec::new(), offset_x: 0, tooltip_bg: bg, tooltip_fg: fg };
            SetWindowPos(self.tooltip, HWND_TOP, x, y, tw, th, 0x0010);
            paint_layered(self.tooltip, &tip);
            ShowWindow(self.tooltip, SW_SHOWNOACTIVATE);
        }
    }

    fn hide_tooltip(&mut self) {
        self.hover_region = None;
        // SAFETY: hiding our own window.
        unsafe {
            if !self.tooltip.is_null() && IsWindow(self.tooltip) != 0 {
                ShowWindow(self.tooltip, SW_HIDE);
            }
        }
    }
}

/// Paints `frame` into a layered window at its current position/size.
unsafe fn paint_layered(hwnd: HWND, frame: &Frame) {
    // SAFETY: caller owns the window; the DIB section matches the frame size
    // and the pixel copy is bounded by both.
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: frame.width as i32,
                biHeight: -(frame.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if !dib.is_null() && !bits.is_null() {
            let len = (frame.width * frame.height * 4) as usize;
            std::ptr::copy_nonoverlapping(frame.bgra.as_ptr(), bits as *mut u8, len.min(frame.bgra.len()));
            let old = SelectObject(dc, dib);
            let size = SIZE { cx: frame.width as i32, cy: frame.height as i32 };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                screen,
                std::ptr::null(),
                &size,
                dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            SelectObject(dc, old);
            DeleteObject(dib);
        }
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

/// Renders tooltip text with GDI into a premultiplied BGRA bitmap.
unsafe fn render_tooltip(text: &str, bg: u32, fg: u32, dpi: i32) -> (i32, i32, Vec<u8>) {
    // SAFETY: all GDI objects are created and freed here; the DIB section is
    // sized from the measured text before anything is drawn into it.
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let font_h = -(13 * dpi / 96).max(10);
        let font = CreateFontW(
            font_h, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0,
            wide("Segoe UI").as_ptr(),
        );
        let old_font = SelectObject(dc, font);
        let mut wide_text = wide(text);
        let mut rect = RECT::default();
        DrawTextW(dc, wide_text.as_mut_ptr(), -1, &mut rect, DT_CALCRECT | DT_LEFT | DT_TOP | DT_NOPREFIX);
        let pad_x = 10 * dpi / 96;
        let pad_y = 6 * dpi / 96;
        let (w, h) = (rect.right - rect.left + pad_x * 2, rect.bottom - rect.top + pad_y * 2);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            SelectObject(dc, old_font);
            DeleteObject(font);
            DeleteDC(dc);
            ReleaseDC(std::ptr::null_mut(), screen);
            return (0, 0, Vec::new());
        }
        let old_dib = SelectObject(dc, dib);
        let brush = CreateSolidBrush(rgb_to_colorref(bg));
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        FillRect(dc, &full, brush);
        DeleteObject(brush);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, rgb_to_colorref(fg));
        let mut text_rect = RECT { left: pad_x, top: pad_y, right: w - pad_x, bottom: h - pad_y };
        DrawTextW(dc, wide_text.as_mut_ptr(), -1, &mut text_rect, DT_LEFT | DT_TOP | DT_NOPREFIX);
        let len = (w * h * 4) as usize;
        let mut pixels = vec![0u8; len];
        std::ptr::copy_nonoverlapping(bits as *const u8, pixels.as_mut_ptr(), len);
        // GDI leaves alpha at 0; the tooltip is opaque.
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        SelectObject(dc, old_dib);
        DeleteObject(dib);
        SelectObject(dc, old_font);
        DeleteObject(font);
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
        (w, h, pixels)
    }
}

fn rgb_to_colorref(rgb: u32) -> u32 {
    ((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF)
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds the State pointer set at creation; messages
    // arrive on the owning thread. The tooltip window has no user data and
    // falls through to DefWindowProcW.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *ptr;
        if msg == state.taskbar_created && state.taskbar_created != 0 {
            // Explorer restarted: the old taskbar (and our child) is gone.
            state.hwnd = std::ptr::null_mut();
            state.bar = std::ptr::null_mut();
            state.hide_tooltip();
            state.ensure_window();
            return 0;
        }
        match msg {
            WM_APP_WAKE => {
                state.drain();
                0
            }
            WM_TIMER => {
                // Follow the notification area / taskbar moving, and recover
                // if Explorer restarted without the broadcast reaching us.
                let bar = FindWindowW(wide("Shell_TrayWnd").as_ptr(), std::ptr::null());
                if bar != state.bar || IsWindow(state.hwnd) == 0 {
                    state.hwnd = std::ptr::null_mut();
                    state.ensure_window();
                } else {
                    state.place_and_paint();
                }
                0
            }
            WM_LBUTTONUP => {
                (state.on_click)();
                0
            }
            WM_MOUSEMOVE => {
                let x = (lparam & 0xFFFF) as i16 as i32;
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_HOVER,
                    hwndTrack: hwnd,
                    dwHoverTime: 400,
                };
                TrackMouseEvent(&mut track);
                let region = state.frame.as_ref().and_then(|f| {
                    f.regions.iter().position(|r| x >= r.x0 && x < r.x1)
                });
                if region != state.hover_region {
                    state.hover_region = region;
                    match region {
                        Some(r) => state.show_tooltip(r),
                        None => state.hide_tooltip(),
                    }
                }
                0
            }
            WM_MOUSEHOVER => 0,
            WM_MOUSELEAVE => {
                state.hide_tooltip();
                0
            }
            WM_DESTROY => {
                KillTimer(hwnd, TIMER_ID);
                if state.hwnd == hwnd {
                    state.hwnd = std::ptr::null_mut();
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
