//! Device battery levels on the taskbar itself — one entry per device, its
//! kind icon (mouse, keyboard, earbuds…) beside the percentage — in a strip
//! embedded left of the notification area, the way dedicated battery
//! monitors show them. Not tray icons: the user asked for the taskbar.
//!
//! Data comes from the device-battery page's 30-second poller
//! (`pages::battery_devices`); this module reconciles a rendered frame
//! against its latest snapshot on a 1-second tick (the short tick only
//! drives the low-battery flash and picks up theme/DPI changes promptly).
//! Devices that report no percentage get no entry; with no entries the
//! strip hides and takes no space. The window itself — embedding, placement,
//! hover tooltips, Explorer-restart recovery — is
//! `wair_win::taskbar_widget`; drawing is here, with tiny-skia stroke paths
//! (Lucide icon paths and rounded stroke digits, no font, no emoji).
//!
//! A low-battery reminder flashes the device's entry inverted for a minute
//! and puts the reminder text in its tooltip; the amber/red number stays
//! after that. (No system toast: rune has no notification API and this
//! crate forbids unsafe code.)

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use rune::AppHandle;
use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::i18n::{t, tf};
use crate::{Page, State, pages};
use wair_battery::{DeviceBattery, DeviceKind};
use wair_win::taskbar_widget::{Frame, Region, TaskbarWidget};

const TICK: Duration = Duration::from_secs(1);

/// The strip's size (percent of the full-height drawing) and horizontal shift
/// (DIPs), mirrored from the settings so the settings sliders move and resize
/// the strip while they drag, before anything is saved. Seeded from the saved
/// settings in [`start`]; the defaults match `BatteryWidget::default()`.
static SCALE: AtomicI32 = AtomicI32::new(wair_core::settings::BatteryWidget::DEFAULT_SCALE);
static OFFSET_X: AtomicI32 = AtomicI32::new(0);

/// Applies a size/position change at once (the settings page, while dragging).
pub fn set_layout(scale: i32, offset_x: i32) {
    let cfg = wair_core::settings::BatteryWidget { scale, offset_x }.normalized();
    SCALE.store(cfg.scale, Ordering::Relaxed);
    OFFSET_X.store(cfg.offset_x, Ordering::Relaxed);
}

/// At or under this (and not charging) the number turns amber; at or under
/// `CRITICAL` it turns red. Matches the page's low threshold of 20.
const LOW: u8 = 20;
const CRITICAL: u8 = 10;

/// How long a low-battery reminder flashes the entry and holds the tooltip.
const ALERT_FOR: Duration = Duration::from_secs(60);

/// One device as drawn: everything the frame depends on, for change checks.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    name: String,
    kind: DeviceKind,
    percent: u8,
    charging: bool,
    alert: bool,
    tooltip: String,
}

/// Starts the battery poller and the widget thread. Called once from
/// `main`'s `on_ready` for real runs (not `--demo`/`--snap`), so the strip
/// is resident from launch, including `--startup` runs with no window.
pub fn start(app: AppHandle<State>) {
    if let Some(core) = crate::backend::get() {
        let cfg = core.battery_widget();
        set_layout(cfg.scale, cfg.offset_x);
    }
    pages::warm_battery();
    let click_app = app.clone();
    let Some(widget) = wair_win::taskbar_widget::spawn(move || {
        pages::warm_battery();
        click_app.update(|s, _| s.page = Page::Battery);
        click_app.open();
    }) else {
        log::warn!("taskbar battery widget not started");
        return;
    };
    let spawned = std::thread::Builder::new().name("wair-battery-widget".into()).spawn(move || {
        run(widget);
    });
    if let Err(e) = spawned {
        log::warn!("battery widget thread not started: {e}");
    }
}

fn run(widget: TaskbarWidget) {
    let mut alerts: HashMap<String, (Instant, String)> = HashMap::new();
    let mut shown: Option<(Vec<Entry>, bool, i32, u32, i32, i32)> = None;
    let mut tick = 0u64;
    loop {
        tick = tick.wrapping_add(1);
        // The one call site for the reminder state machine: each reminder is
        // returned exactly once, and lands on the named device's entry as a
        // minute of flashing.
        for alert in pages::low_battery_alerts() {
            let text = tf("battery.lowAlert", &[("name", &alert.name), ("pct", &alert.percent.to_string())]);
            log::warn!("low battery: {text}");
            alerts.insert(alert.name, (Instant::now() + ALERT_FOR, text));
        }
        alerts.retain(|_, (until, _)| Instant::now() < *until);

        let light = wair_win::theme::taskbar_uses_light();
        let Some((height, dpi)) = wair_win::taskbar_widget::taskbar_metrics() else {
            std::thread::sleep(TICK);
            continue;
        };
        let entries: Vec<Entry> = pages::battery_devices()
            .iter()
            .filter_map(|d| {
                let percent = d.percent?.min(100);
                let charging = d.charging == Some(true);
                let alerting = !charging
                    && percent <= LOW
                    && alerts.get(&d.name).is_some_and(|(until, _)| Instant::now() < *until);
                Some(Entry {
                    name: d.name.clone(),
                    kind: d.kind,
                    percent,
                    charging,
                    alert: alerting && tick % 2 == 0,
                    tooltip: if alerting {
                        alerts[&d.name].1.clone()
                    } else {
                        tooltip(d, percent)
                    },
                })
            })
            .collect();

        let (scale, offset_x) = (SCALE.load(Ordering::Relaxed), OFFSET_X.load(Ordering::Relaxed));
        let signature = (entries.clone(), light, height, dpi, scale, offset_x);
        if shown.as_ref() != Some(&signature) {
            if entries.is_empty() {
                widget.hide();
            } else {
                widget.show(render(&entries, light, height, dpi, scale, offset_x));
            }
            shown = Some(signature);
        }
        std::thread::sleep(TICK);
    }
}

/// "Name\n85% · Charging" (the state only when charging or low); earbuds with
/// per-bud levels append them ("75% · Left 80% · Right 75% · Case 40%", the
/// headline staying the weaker bud).
fn tooltip(device: &DeviceBattery, percent: u8) -> String {
    let pct = tf("battery.pct", &[("pct", &percent.to_string())]);
    let state = if device.charging == Some(true) {
        Some(t("battery.stateCharging"))
    } else if percent <= LOW {
        Some(t("battery.stateLow"))
    } else {
        None
    };
    let buds = device
        .buds
        .and_then(|b| b.summary(&t("battery.left"), &t("battery.right"), &t("battery.case")));
    let mut line = pct;
    if let Some(buds) = buds {
        line.push_str(" \u{b7} ");
        line.push_str(&buds);
    }
    if let Some(state) = state {
        line.push_str(" \u{b7} ");
        line.push_str(&state);
    }
    format!("{}\n{line}", device.name)
}

// ---- drawing ----------------------------------------------------------------------------------

/// The number/icon colour: green while charging, red at `CRITICAL` or under,
/// amber at `LOW` or under, else the taskbar's ink. Charging wins over low:
/// it is recovering.
fn ink(percent: u8, charging: bool, light: bool) -> Color {
    let c = Color::from_rgba8;
    match (light, charging, percent) {
        (true, true, _) => c(0x24, 0x8A, 0x3D, 255),
        (false, true, _) => c(0x30, 0xD1, 0x58, 255),
        (true, false, p) if p <= CRITICAL => c(0xD7, 0x00, 0x15, 255),
        (false, false, p) if p <= CRITICAL => c(0xFF, 0x45, 0x3A, 255),
        (true, false, p) if p <= LOW => c(0xC9, 0x34, 0x00, 255),
        (false, false, p) if p <= LOW => c(0xFF, 0x9F, 0x0A, 255),
        (true, false, _) => c(0x1B, 0x1B, 0x1B, 255),
        (false, false, _) => c(255, 255, 255, 255),
    }
}

fn paint(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn stroke(width: f32) -> Stroke {
    Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() }
}

/// Layout of one entry at this taskbar height: icon box, then digits + %.
struct Layout {
    pad: f32,
    icon: f32,
    gap: f32,
    digit_h: f32,
}

impl Layout {
    /// Sized against a virtual height: the taskbar height times the user's
    /// scale, so icon and digits shrink or grow together and stay centred in
    /// the real bar (the frame itself is always the bar's full height).
    fn new(height: i32, scale: i32) -> Layout {
        let h = height as f32 * scale as f32 / 100.0;
        Layout { pad: h * 0.16, icon: h * 0.56, gap: h * 0.10, digit_h: h * 0.40 }
    }

    /// Width of the percentage text ("85%" / "100%") in digit units.
    fn text_w(&self, percent: u8) -> f32 {
        let digits = percent.to_string().len() as f32;
        // Digit box 0.6 wide, 0.18 gap; the % sign takes 0.85.
        (digits * 0.6 + digits * 0.18 + 0.85) * self.digit_h
    }

    fn entry_w(&self, percent: u8) -> f32 {
        self.pad * 2.0 + self.icon + self.gap + self.text_w(percent)
    }
}

/// The whole strip: entries side by side, transparent background so the
/// taskbar shows through, regions for hover tooltips.
fn render(entries: &[Entry], light: bool, height: i32, _dpi: u32, scale: i32, offset_x: i32) -> Frame {
    let layout = Layout::new(height, scale);
    let width: f32 = entries.iter().map(|e| layout.entry_w(e.percent)).sum();
    let (w, h) = ((width.ceil() as u32).clamp(1, 4096), height.clamp(1, 512) as u32);
    let mut regions = Vec::new();
    let bgra = Pixmap::new(w, h).map(|mut pixmap| {
        // Alpha 1 everywhere: invisible, but a layered window hit-tests by
        // alpha, so fully transparent pixels would let clicks and hover
        // fall through to the taskbar between the glyphs.
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, w as f32, h as f32) {
            pixmap.fill_rect(rect, &paint(Color::from_rgba8(0, 0, 0, 1)), Transform::identity(), None);
        }
        let mut x = 0.0f32;
        for entry in entries {
            let ew = layout.entry_w(entry.percent);
            draw_entry(&mut pixmap, entry, light, &layout, x, height as f32);
            regions.push(Region {
                x0: x as i32,
                x1: (x + ew) as i32,
                tooltip: entry.tooltip.clone(),
            });
            x += ew;
        }
        // tiny-skia gives premultiplied RGBA; the layered window wants BGRA.
        let mut px = pixmap.take();
        for p in px.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        px
    });
    Frame {
        width: w,
        height: h,
        // Always exactly w*h*4: a short buffer must never reach the
        // layered-window paint.
        bgra: {
            let mut px = bgra.unwrap_or_default();
            px.resize((w as usize) * (h as usize) * 4, 0);
            px
        },
        regions,
        offset_x,
        tooltip_bg: if light { 0xF9F9F9 } else { 0x2C2C2C },
        tooltip_fg: if light { 0x1B1B1B } else { 0xFFFFFF },
    }
}

fn draw_entry(pixmap: &mut Pixmap, entry: &Entry, light: bool, layout: &Layout, x: f32, height: f32) {
    let state = ink(entry.percent, entry.charging, light);
    let ew = layout.entry_w(entry.percent);
    // The alert frame inverts: the state colour fills the entry, ink contrasts.
    let color = if entry.alert {
        if entry.percent <= CRITICAL { Color::WHITE } else { Color::from_rgba8(0x1B, 0x1B, 0x1B, 255) }
    } else {
        state
    };
    if entry.alert {
        let inset = height * 0.08;
        if let Some(rect) = Rect::from_xywh(x + inset / 2.0, inset, ew - inset, height - inset * 2.0) {
            pixmap.fill_rect(rect, &paint(state), Transform::identity(), None);
        }
    }
    // Device icon, vertically centred.
    let icon_y = (height - layout.icon) / 2.0;
    draw_kind(pixmap, entry.kind, x + layout.pad, icon_y, layout.icon, color, entry.percent);
    if entry.charging {
        // A small bolt at the icon's top-right corner.
        let bx = x + layout.pad + layout.icon * 0.78;
        let by = icon_y - layout.icon * 0.06;
        let bs = layout.icon * 0.34;
        if let Some(path) = svg_path(ZAP, bx, by, bs / 24.0) {
            pixmap.fill_path(&path, &paint(color), tiny_skia::FillRule::Winding, Transform::identity(), None);
        }
    }
    // Percentage digits + %, vertically centred.
    let text = entry.percent.to_string();
    let scale = layout.digit_h;
    let mut dx = x + layout.pad + layout.icon + layout.gap;
    let dy = (height - scale) / 2.0;
    let sw = (scale * 0.135).clamp(1.2, scale * 0.18);
    for ch in text.chars() {
        if let Some(path) = svg_path(digit_path(ch), dx, dy, scale / 100.0) {
            pixmap.stroke_path(&path, &paint(color), &stroke(sw), Transform::identity(), None);
        }
        dx += (0.6 + 0.18) * scale;
    }
    if let Some(path) = svg_path(PERCENT, dx, dy, scale / 100.0) {
        pixmap.stroke_path(&path, &paint(color), &stroke(sw), Transform::identity(), None);
    }
}

/// Lucide icon paths (https://lucide.dev, ISC license — see
/// THIRD-PARTY-NOTICES.txt), in Lucide's 24 × 24 grid, stroked at the
/// library's stroke-width 2 with round caps/joins. Rect/circle/line
/// elements from the source SVGs are written out as equivalent paths.
const MOUSE: &str = "M5 9a7 7 0 0 1 14 0v6a7 7 0 0 1-14 0Z M12 6v4";
const KEYBOARD: &str = "M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2Z \
    M6 8h.01 M10 8h.01 M14 8h.01 M18 8h.01 M8 12h.01 M12 12h.01 M16 12h.01 M7 16h10";
const EARBUDS: &str = "M18 3a4 4 90 0 0-4 4v12a2 2 90 0 0 4 0v-8a5 5 90 0 0 3.75-1.693 \
    a1 1 90 0 0 .25-.661V5.354a1 1 90 0 0-.25-.661A5 5 90 0 0 18 3 \
    M6 3a4 4 0 0 1 4 4v12a2 2 0 0 1-4 0v-8a5 5 0 0 1-3.75-1.693 \
    A1 1 0 0 1 2 8.646V5.354a1 1 0 0 1 .25-.661A5 5 0 0 1 6 3";
const HEADSET: &str = "M3 11h3a2 2 0 0 1 2 2v3a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z \
    M3 11a9 9 0 1 1 18 0v5a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3 \
    M21 16v2a4 4 0 0 1-4 4h-5";
const GAMEPAD: &str = "M6 11h4 M8 9v4 M15 12h.01 M18 10h.01 \
    M17.32 5H6.68a4 4 0 0 0-3.978 3.59l-.017.152C2.604 9.416 2 14.456 2 16a3 3 0 0 0 3 3c1 0 1.5-.5 2-1l1.414-1.414A2 2 0 0 1 9.828 16h4.344a2 2 0 0 1 1.414.586L17 18c.5.5 1 1 2 1a3 3 0 0 0 3-3c0-1.545-.604-6.584-.685-7.258q-.01-.075-.017-.151A4 4 0 0 0 17.32 5";
const SPEAKER: &str = "M6 2h12a2 2 0 0 1 2 2v16a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2Z \
    M12 6h.01 M8 14a4 4 0 1 0 8 0a4 4 0 1 0-8 0 M12 14h.01";
const BATTERY: &str = "M4 6h12a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2Z M22 10v4";
const ZAP: &str = "M15.914 4a1.5 1.5 0 0 0-2.474-1.561l-9 9A1.5 1.5 0 0 0 5.5 14h4.002a.5.5 0 0 1 .471.666L8.086 20a1.5 1.5 0 0 0 2.475 1.56l9-9A1.5 1.5 0 0 0 18.5 10h-3.997a.5.5 0 0 1-.472-.667Z";

/// Percentage sign in an 85 × 100 box, matching the digits below.
const PERCENT: &str = "M20 7a13 13 0 1 0 0 26a13 13 0 1 0 0-26 \
    M65 67a13 13 0 1 0 0 26a13 13 0 1 0 0-26 M74 6L12 94";

/// One digit as a rounded stroke path in a 62 × 100 box — tabular, open
/// forms that stay legible at taskbar size, stroke weight matched to the
/// Lucide icons beside them.
fn digit_path(ch: char) -> &'static str {
    match ch {
        '0' => "M31 4C46 4 56 18 56 50C56 82 46 96 31 96C16 96 6 82 6 50C6 18 16 4 31 4Z",
        '1' => "M15 21L33 5V95",
        '2' => "M10 31C10 15 20 5 32 5C45 5 54 14 54 27C54 44 38 55 24 68L8 94H56",
        '3' => "M12 16C18 8 26 5 33 5C46 5 54 13 54 25C54 37 46 44 34 46C47 48 56 56 56 70C56 85 46 95 32 95C22 95 14 91 8 84",
        '4' => "M40 95V5L6 68H58",
        '5' => "M54 6H14V42C20 36 27 34 34 34C47 34 56 44 56 62C56 81 46 95 31 95C20 95 11 90 6 82",
        '6' => "M50 14C42 6 30 4 22 12C12 22 7 38 7 58C7 80 17 95 32 95C47 95 56 83 56 68C56 53 47 43 33 43C22 43 13 49 8 59",
        '7' => "M6 6H56L30 95",
        '8' => "M31 46C20 46 12 37 12 26C12 13 20 5 31 5C42 5 50 13 50 26C50 37 42 46 31 46C18 46 8 56 8 71C8 86 18 95 31 95C44 95 54 86 54 71C54 56 44 46 31 46Z",
        '9' => "M12 86C20 94 32 96 40 88C50 78 55 62 55 42C55 20 45 5 30 5C15 5 6 17 6 32C6 47 15 57 29 57C40 57 49 51 54 41",
        _ => "",
    }
}

/// Parses the subset of SVG path syntax the constants above use
/// (M/L/H/V/C/Q/A/Z, absolute and relative, implicit repeats), scaled by
/// `k` and offset to (x, y). Arc flags in the constants are space-separated,
/// so plain float scanning is unambiguous.
fn svg_path(d: &str, x: f32, y: f32, k: f32) -> Option<tiny_skia::Path> {
    let bytes = d.as_bytes();
    let mut i = 0usize;
    let mut pb = PathBuilder::new();
    let (mut cx, mut cy) = (0.0f32, 0.0f32); // current point
    let (mut sx, mut sy) = (0.0f32, 0.0f32); // subpath start
    let mut cmd = 0u8;
    let pt = |px: f32, py: f32| (x + px * k, y + py * k);
    let num = |i: &mut usize| -> Option<f32> {
        while *i < bytes.len() && (bytes[*i] == b' ' || bytes[*i] == b',') {
            *i += 1;
        }
        let start = *i;
        if *i < bytes.len() && (bytes[*i] == b'-' || bytes[*i] == b'+') {
            *i += 1;
        }
        let mut dot = false;
        while *i < bytes.len() && (bytes[*i].is_ascii_digit() || bytes[*i] == b'.') {
            if bytes[*i] == b'.' {
                if dot {
                    break;
                }
                dot = true;
            }
            *i += 1;
        }
        if *i == start {
            return None;
        }
        d[start..*i].parse().ok()
    };
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
            if cmd == b'Z' || cmd == b'z' {
                pb.close();
                cx = sx;
                cy = sy;
                cmd = 0;
                continue;
            }
        }
        if cmd == 0 {
            return None;
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                cx = ox + num(&mut i)?;
                cy = oy + num(&mut i)?;
                sx = cx;
                sy = cy;
                let (px, py) = pt(cx, cy);
                pb.move_to(px, py);
                cmd = if rel { b'l' } else { b'L' };
            }
            b'L' => {
                cx = ox + num(&mut i)?;
                cy = oy + num(&mut i)?;
                let (px, py) = pt(cx, cy);
                pb.line_to(px, py);
            }
            b'H' => {
                cx = ox + num(&mut i)?;
                let (px, py) = pt(cx, cy);
                pb.line_to(px, py);
            }
            b'V' => {
                cy = oy + num(&mut i)?;
                let (px, py) = pt(cx, cy);
                pb.line_to(px, py);
            }
            b'C' => {
                let (x1, y1) = (ox + num(&mut i)?, oy + num(&mut i)?);
                let (x2, y2) = (ox + num(&mut i)?, oy + num(&mut i)?);
                cx = ox + num(&mut i)?;
                cy = oy + num(&mut i)?;
                let (a, b) = pt(x1, y1);
                let (c, e) = pt(x2, y2);
                let (px, py) = pt(cx, cy);
                pb.cubic_to(a, b, c, e, px, py);
            }
            b'Q' => {
                let (x1, y1) = (ox + num(&mut i)?, oy + num(&mut i)?);
                cx = ox + num(&mut i)?;
                cy = oy + num(&mut i)?;
                let (a, b) = pt(x1, y1);
                let (px, py) = pt(cx, cy);
                pb.quad_to(a, b, px, py);
            }
            b'A' => {
                let rx = num(&mut i)?;
                let ry = num(&mut i)?;
                let rot = num(&mut i)?;
                let large = num(&mut i)? != 0.0;
                let sweep = num(&mut i)? != 0.0;
                let (ex, ey) = (ox + num(&mut i)?, oy + num(&mut i)?);
                arc_to(&mut pb, cx, cy, rx, ry, rot, large, sweep, ex, ey, &pt);
                cx = ex;
                cy = ey;
            }
            _ => return None,
        }
    }
    pb.finish()
}

/// SVG elliptical arc (endpoint form) as cubic segments, per the SVG spec's
/// endpoint-to-centre conversion.
#[allow(clippy::too_many_arguments)]
fn arc_to(
    pb: &mut PathBuilder,
    x1: f32,
    y1: f32,
    mut rx: f32,
    mut ry: f32,
    rot_deg: f32,
    large: bool,
    sweep: bool,
    x2: f32,
    y2: f32,
    pt: &dyn Fn(f32, f32) -> (f32, f32),
) {
    if rx == 0.0 || ry == 0.0 || (x1 == x2 && y1 == y2) {
        let (px, py) = pt(x2, y2);
        pb.line_to(px, py);
        return;
    }
    rx = rx.abs();
    ry = ry.abs();
    let phi = rot_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let (dx, dy) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
    let x1p = cos_phi * dx + sin_phi * dy;
    let y1p = -sin_phi * dx + cos_phi * dy;
    let lambda = x1p * x1p / (rx * rx) + y1p * y1p / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = (rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p).max(0.0);
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let mut co = (num / den).sqrt();
    if large == sweep {
        co = -co;
    }
    let cxp = co * rx * y1p / ry;
    let cyp = -co * ry * x1p / rx;
    let cx = cos_phi * cxp - sin_phi * cyp + (x1 + x2) / 2.0;
    let cy = sin_phi * cxp + cos_phi * cyp + (y1 + y2) / 2.0;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| {
        let dot = (ux * vx + uy * vy) / ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt();
        let mut a = dot.clamp(-1.0, 1.0).acos();
        if ux * vy - uy * vx < 0.0 {
            a = -a;
        }
        a
    };
    let start = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut delta = angle((x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry);
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    }
    if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let segments = (delta.abs() / (std::f32::consts::FRAC_PI_2)).ceil().max(1.0) as usize;
    let step = delta / segments as f32;
    let kappa = 4.0 / 3.0 * (step / 4.0).tan();
    let point = |t: f32| {
        let (sin_t, cos_t) = t.sin_cos();
        (
            cx + rx * cos_t * cos_phi - ry * sin_t * sin_phi,
            cy + rx * cos_t * sin_phi + ry * sin_t * cos_phi,
        )
    };
    let deriv = |t: f32| {
        let (sin_t, cos_t) = t.sin_cos();
        (
            -rx * sin_t * cos_phi - ry * cos_t * sin_phi,
            -rx * sin_t * sin_phi + ry * cos_t * cos_phi,
        )
    };
    for seg in 0..segments {
        let t0 = start + step * seg as f32;
        let t1 = t0 + step;
        let (ax, ay) = point(t0);
        let (bx, by) = point(t1);
        let (dax, day) = deriv(t0);
        let (dbx, dby) = deriv(t1);
        let (c1x, c1y) = pt(ax + kappa * dax, ay + kappa * day);
        let (c2x, c2y) = pt(bx - kappa * dbx, by - kappa * dby);
        let (px, py) = pt(bx, by);
        pb.cubic_to(c1x, c1y, c2x, c2y, px, py);
    }
}

/// The device glyph in a 1 × 1 box at (x, y) with side `s`: a Lucide icon
/// stroked at the library's relative weight (2 on its 24 grid).
fn draw_kind(pixmap: &mut Pixmap, kind: DeviceKind, x: f32, y: f32, s: f32, color: Color, percent: u8) {
    let d = match kind {
        DeviceKind::Mouse => MOUSE,
        DeviceKind::Keyboard => KEYBOARD,
        DeviceKind::Earbuds => EARBUDS,
        DeviceKind::Headset => HEADSET,
        DeviceKind::Gamepad => GAMEPAD,
        DeviceKind::Speaker => SPEAKER,
        DeviceKind::Other => BATTERY,
    };
    if let Some(path) = svg_path(d, x, y, s / 24.0) {
        pixmap.stroke_path(&path, &paint(color), &stroke(s * 2.0 / 24.0), Transform::identity(), None);
    }
    if kind == DeviceKind::Other {
        // Fill the battery body to the level (inner box x 4…16, y 9…15).
        let fill_w = 11.0 * f32::from(percent) / 100.0;
        if fill_w > 0.4 {
            if let Some(rect) =
                Rect::from_xywh(x + 4.5 * s / 24.0, y + 9.5 * s / 24.0, fill_w * s / 24.0, 5.0 * s / 24.0)
            {
                pixmap.fill_rect(rect, &paint(color), Transform::identity(), None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: DeviceKind, percent: u8, charging: bool, alert: bool) -> Entry {
        Entry {
            name: "Device".into(),
            kind,
            percent,
            charging,
            alert,
            tooltip: "Device".into(),
        }
    }

    #[test]
    fn every_kind_renders_with_ink_at_taskbar_heights() {
        for kind in [
            DeviceKind::Mouse,
            DeviceKind::Keyboard,
            DeviceKind::Earbuds,
            DeviceKind::Headset,
            DeviceKind::Gamepad,
            DeviceKind::Speaker,
            DeviceKind::Other,
        ] {
            for height in [40, 48, 72, 96] {
                let frame = render(&[entry(kind, 85, false, false)], false, height, 96, 100, 0);
                assert_eq!(frame.height, height as u32);
                assert_eq!(frame.bgra.len(), (frame.width * frame.height * 4) as usize);
                assert!(frame.bgra.chunks(4).any(|p| p[3] == 255), "{kind:?} at {height}px");
                assert_eq!(frame.regions.len(), 1);
            }
        }
    }

    #[test]
    fn kinds_draw_differently() {
        let mouse = render(&[entry(DeviceKind::Mouse, 85, false, false)], false, 48, 96, 100, 0);
        let keyboard = render(&[entry(DeviceKind::Keyboard, 85, false, false)], false, 48, 96, 100, 0);
        assert_ne!(mouse.bgra, keyboard.bgra);
    }

    #[test]
    fn width_grows_with_devices_and_digits() {
        let one = render(&[entry(DeviceKind::Mouse, 9, false, false)], false, 48, 96, 100, 0);
        let three_digits = render(&[entry(DeviceKind::Mouse, 100, false, false)], false, 48, 96, 100, 0);
        let two = render(
            &[entry(DeviceKind::Mouse, 9, false, false), entry(DeviceKind::Keyboard, 9, false, false)],
            false,
            48,
            96,
            100,
            0,
        );
        assert!(three_digits.width > one.width);
        assert!(two.width > one.width);
        assert_eq!(two.regions.len(), 2);
        assert!(two.regions[1].x0 >= two.regions[0].x1 - 1);
    }

    #[test]
    fn state_colours_and_alert_inversion() {
        assert_eq!(ink(5, true, false), Color::from_rgba8(0x30, 0xD1, 0x58, 255));
        assert_eq!(ink(10, false, false), Color::from_rgba8(0xFF, 0x45, 0x3A, 255));
        assert_eq!(ink(20, false, false), Color::from_rgba8(0xFF, 0x9F, 0x0A, 255));
        assert_eq!(ink(21, false, false), Color::from_rgba8(255, 255, 255, 255));
        assert_eq!(ink(21, false, true), Color::from_rgba8(0x1B, 0x1B, 0x1B, 255));
        let normal = render(&[entry(DeviceKind::Mouse, 8, false, false)], false, 48, 96, 100, 0);
        let alert = render(&[entry(DeviceKind::Mouse, 8, false, true)], false, 48, 96, 100, 0);
        assert_ne!(normal.bgra, alert.bgra);
        // Charging draws the bolt: same level, different pixels.
        let charging = render(&[entry(DeviceKind::Mouse, 8, true, false)], false, 48, 96, 100, 0);
        assert_ne!(normal.bgra, charging.bgra);
    }

    #[test]
    fn scale_shrinks_the_strip_and_offset_rides_along() {
        let full = render(&[entry(DeviceKind::Mouse, 75, false, false)], false, 48, 96, 100, 0);
        let small = render(&[entry(DeviceKind::Mouse, 75, false, false)], false, 48, 96, 70, -40);
        // Same frame height (the bar's), narrower strip, offset carried to placement.
        assert_eq!(small.height, full.height);
        assert!(small.width < full.width);
        assert_eq!(small.offset_x, -40);
        let big = render(&[entry(DeviceKind::Mouse, 75, false, false)], false, 48, 96, 150, 0);
        assert!(big.width > full.width);
        assert!(big.bgra.chunks(4).any(|p| p[3] == 255));
    }

    #[test]
    fn every_digit_and_icon_path_parses() {
        for ch in '0'..='9' {
            assert!(svg_path(digit_path(ch), 0.0, 0.0, 1.0).is_some(), "{ch}");
        }
        for d in [MOUSE, KEYBOARD, EARBUDS, HEADSET, GAMEPAD, SPEAKER, BATTERY, ZAP, PERCENT] {
            assert!(svg_path(d, 0.0, 0.0, 1.0).is_some());
        }
    }
}
