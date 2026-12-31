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
//! (hand-drawn digits and device glyphs, no font, no emoji).
//!
//! A low-battery reminder flashes the device's entry inverted for a minute
//! and puts the reminder text in its tooltip; the amber/red number stays
//! after that. (No system toast: rune has no notification API and this
//! crate forbids unsafe code.)

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rune::AppHandle;
use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::i18n::{t, tf};
use crate::{Page, State, pages};
use wair_battery::{DeviceBattery, DeviceKind};
use wair_win::taskbar_widget::{Frame, Region, TaskbarWidget};

const TICK: Duration = Duration::from_secs(1);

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
    let mut shown: Option<(Vec<Entry>, bool, i32, u32)> = None;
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

        let signature = (entries.clone(), light, height, dpi);
        if shown.as_ref() != Some(&signature) {
            if entries.is_empty() {
                widget.hide();
            } else {
                widget.show(render(&entries, light, height, dpi));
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
    fn new(height: i32) -> Layout {
        let h = height as f32;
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
fn render(entries: &[Entry], light: bool, height: i32, _dpi: u32) -> Frame {
    let layout = Layout::new(height);
    let width: f32 = entries.iter().map(|e| layout.entry_w(e.percent)).sum();
    let (w, h) = (width.ceil() as u32, height.max(1) as u32);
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
        bgra: bgra.unwrap_or_default(),
        regions,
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
        let bolt = [(0.55, 0.0), (0.15, 0.55), (0.42, 0.55), (0.3, 1.0), (0.85, 0.4), (0.55, 0.4)];
        let mut pb = PathBuilder::new();
        for (i, &(px, py)) in bolt.iter().enumerate() {
            if i == 0 { pb.move_to(bx + px * bs, by + py * bs) } else { pb.line_to(bx + px * bs, by + py * bs) }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            pixmap.fill_path(&path, &paint(color), tiny_skia::FillRule::Winding, Transform::identity(), None);
        }
    }
    // Percentage digits + %, vertically centred.
    let text = entry.percent.to_string();
    let scale = layout.digit_h;
    let mut dx = x + layout.pad + layout.icon + layout.gap;
    let dy = (height - scale) / 2.0;
    let sw = (scale * 0.15).clamp(1.2, scale * 0.2);
    for ch in text.chars() {
        for line in digit(ch) {
            draw_polyline(pixmap, &line, dx, dy, scale, color, sw);
        }
        dx += (0.6 + 0.18) * scale;
    }
    draw_percent_sign(pixmap, dx, dy, scale, color, sw);
}

fn draw_polyline(pixmap: &mut Pixmap, line: &[(f32, f32)], x: f32, y: f32, scale: f32, color: Color, sw: f32) {
    let mut pb = PathBuilder::new();
    for (i, &(px, py)) in line.iter().enumerate() {
        if i == 0 { pb.move_to(x + px * scale, y + py * scale) } else { pb.line_to(x + px * scale, y + py * scale) }
    }
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, &paint(color), &stroke(sw), Transform::identity(), None);
    }
}

fn draw_percent_sign(pixmap: &mut Pixmap, x: f32, y: f32, scale: f32, color: Color, sw: f32) {
    for line in [arc(0.2, 0.2, 0.16, 0.16, -90.0, 270.0), arc(0.65, 0.8, 0.16, 0.16, -90.0, 270.0)] {
        draw_polyline(pixmap, &line, x, y, scale, color, sw);
    }
    draw_polyline(pixmap, &[(0.78, 0.05), (0.08, 0.95)], x, y, scale, color, sw);
}

/// Points along an ellipse arc, angles in degrees, y down (0 = right, 90 = bottom).
fn arc(cx: f32, cy: f32, rx: f32, ry: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
    let steps = (((to - from).abs() / 15.0).ceil() as usize).max(2);
    (0..=steps)
        .map(|i| {
            let a = (from + (to - from) * i as f32 / steps as f32).to_radians();
            (cx + rx * a.cos(), cy + ry * a.sin())
        })
        .collect()
}

/// One digit as stroke polylines in a 0.6 × 1 box. Hand-drawn paths rather
/// than a font: at taskbar sizes a scaled font clogs, these strokes stay open.
fn digit(ch: char) -> Vec<Vec<(f32, f32)>> {
    match ch {
        '0' => vec![arc(0.3, 0.5, 0.27, 0.47, -90.0, 270.0)],
        '1' => vec![vec![(0.1, 0.2), (0.32, 0.02), (0.32, 0.98)], vec![(0.1, 0.98), (0.52, 0.98)]],
        '2' => {
            let mut line = arc(0.3, 0.27, 0.26, 0.24, 180.0, 380.0);
            line.extend([(0.05, 0.98), (0.56, 0.98)]);
            vec![line]
        }
        '3' => {
            let mut line = arc(0.28, 0.25, 0.24, 0.23, 200.0, 420.0);
            line.extend(arc(0.28, 0.72, 0.26, 0.26, -60.0, 200.0));
            vec![line]
        }
        '4' => vec![vec![(0.44, 0.98), (0.44, 0.02), (0.04, 0.66), (0.58, 0.66)]],
        '5' => {
            let mut line = vec![(0.54, 0.03), (0.09, 0.03), (0.09, 0.42), (0.3, 0.4)];
            line.extend(arc(0.3, 0.68, 0.26, 0.28, -80.0, 200.0));
            vec![line]
        }
        '6' => {
            let mut line = arc(0.32, 0.38, 0.24, 0.36, -50.0, -200.0);
            line.extend(arc(0.3, 0.7, 0.27, 0.28, 180.0, 540.0));
            vec![line]
        }
        '7' => vec![vec![(0.04, 0.03), (0.57, 0.03), (0.28, 0.98)]],
        '8' => vec![
            arc(0.3, 0.26, 0.23, 0.24, -90.0, 270.0),
            arc(0.3, 0.72, 0.26, 0.26, -90.0, 270.0),
        ],
        '9' => {
            let mut line = arc(0.3, 0.3, 0.27, 0.28, -90.0, 270.0);
            line.extend([(0.57, 0.3), (0.42, 0.85), (0.16, 0.98)]);
            vec![line]
        }
        _ => Vec::new(),
    }
}

/// The device glyph in a 1 × 1 box at (x, y) with side `s`, stroke-drawn.
fn draw_kind(pixmap: &mut Pixmap, kind: DeviceKind, x: f32, y: f32, s: f32, color: Color, percent: u8) {
    let sw = (s * 0.09).clamp(1.2, s * 0.14);
    let line = |pixmap: &mut Pixmap, pts: &[(f32, f32)]| draw_polyline(pixmap, pts, x, y, s, color, sw);
    match kind {
        DeviceKind::Mouse => {
            // Rounded body, button split, scroll wheel.
            let mut body = arc(0.5, 0.32, 0.3, 0.28, 180.0, 360.0);
            body.extend([(0.8, 0.72)]);
            body.extend(arc(0.5, 0.72, 0.3, 0.24, 0.0, 180.0));
            body.push((0.2, 0.32));
            line(pixmap, &body);
            line(pixmap, &[(0.2, 0.38), (0.8, 0.38)]);
            line(pixmap, &[(0.5, 0.12), (0.5, 0.3)]);
        }
        DeviceKind::Keyboard => {
            line(pixmap, &[(0.04, 0.24), (0.96, 0.24), (0.96, 0.76), (0.04, 0.76), (0.04, 0.24)]);
            for row in 0..2 {
                let ky = 0.38 + row as f32 * 0.16;
                for col in 0..5 {
                    let kx = 0.14 + col as f32 * 0.18;
                    line(pixmap, &[(kx, ky), (kx + 0.07, ky)]);
                }
            }
            line(pixmap, &[(0.3, 0.68), (0.7, 0.68)]);
        }
        DeviceKind::Earbuds => {
            // Two buds: round head, stem down-inward.
            for (cx, dir) in [(0.3f32, 1.0f32), (0.7, -1.0)] {
                line(pixmap, &arc(cx, 0.34, 0.17, 0.2, -90.0, 270.0));
                line(pixmap, &[(cx + dir * 0.1, 0.48), (cx + dir * 0.16, 0.9)]);
            }
        }
        DeviceKind::Headset => {
            line(pixmap, &arc(0.5, 0.52, 0.36, 0.42, 180.0, 360.0));
            line(pixmap, &[(0.14, 0.52), (0.14, 0.78), (0.28, 0.78), (0.28, 0.52)]);
            line(pixmap, &[(0.72, 0.52), (0.72, 0.78), (0.86, 0.78), (0.86, 0.52)]);
            line(pixmap, &[(0.86, 0.78), (0.86, 0.92), (0.62, 0.92)]);
        }
        DeviceKind::Gamepad => {
            let mut body = vec![(0.22, 0.3), (0.78, 0.3)];
            body.extend(arc(0.82, 0.55, 0.16, 0.26, -60.0, 120.0));
            body.extend([(0.68, 0.68), (0.32, 0.68)]);
            body.extend(arc(0.18, 0.55, 0.16, 0.26, 60.0, 240.0));
            body.push((0.22, 0.3));
            line(pixmap, &body);
            // D-pad and buttons.
            line(pixmap, &[(0.3, 0.42), (0.3, 0.62)]);
            line(pixmap, &[(0.2, 0.52), (0.4, 0.52)]);
            line(pixmap, &arc(0.68, 0.44, 0.045, 0.045, -90.0, 270.0));
            line(pixmap, &arc(0.78, 0.56, 0.045, 0.045, -90.0, 270.0));
        }
        DeviceKind::Speaker => {
            line(pixmap, &[(0.12, 0.4), (0.3, 0.4), (0.52, 0.2), (0.52, 0.8), (0.3, 0.6), (0.12, 0.6), (0.12, 0.4)]);
            line(pixmap, &arc(0.56, 0.5, 0.18, 0.22, -55.0, 55.0));
            line(pixmap, &arc(0.56, 0.5, 0.32, 0.38, -55.0, 55.0));
        }
        DeviceKind::Other => {
            // A battery outline filled to the level.
            line(pixmap, &[(0.06, 0.3), (0.8, 0.3), (0.8, 0.7), (0.06, 0.7), (0.06, 0.3)]);
            line(pixmap, &[(0.88, 0.42), (0.88, 0.58)]);
            let fill_w = 0.66 * f32::from(percent) / 100.0;
            if fill_w > 0.02 {
                if let Some(rect) = Rect::from_xywh(x + 0.1 * s, y + 0.36 * s, fill_w * s, 0.28 * s) {
                    pixmap.fill_rect(rect, &paint(color), Transform::identity(), None);
                }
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
                let frame = render(&[entry(kind, 85, false, false)], false, height, 96);
                assert_eq!(frame.height, height as u32);
                assert_eq!(frame.bgra.len(), (frame.width * frame.height * 4) as usize);
                assert!(frame.bgra.chunks(4).any(|p| p[3] == 255), "{kind:?} at {height}px");
                assert_eq!(frame.regions.len(), 1);
            }
        }
    }

    #[test]
    fn kinds_draw_differently() {
        let mouse = render(&[entry(DeviceKind::Mouse, 85, false, false)], false, 48, 96);
        let keyboard = render(&[entry(DeviceKind::Keyboard, 85, false, false)], false, 48, 96);
        assert_ne!(mouse.bgra, keyboard.bgra);
    }

    #[test]
    fn width_grows_with_devices_and_digits() {
        let one = render(&[entry(DeviceKind::Mouse, 9, false, false)], false, 48, 96);
        let three_digits = render(&[entry(DeviceKind::Mouse, 100, false, false)], false, 48, 96);
        let two = render(
            &[entry(DeviceKind::Mouse, 9, false, false), entry(DeviceKind::Keyboard, 9, false, false)],
            false,
            48,
            96,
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
        let normal = render(&[entry(DeviceKind::Mouse, 8, false, false)], false, 48, 96);
        let alert = render(&[entry(DeviceKind::Mouse, 8, false, true)], false, 48, 96);
        assert_ne!(normal.bgra, alert.bgra);
        // Charging draws the bolt: same level, different pixels.
        let charging = render(&[entry(DeviceKind::Mouse, 8, true, false)], false, 48, 96);
        assert_ne!(normal.bgra, charging.bgra);
    }

    #[test]
    fn every_digit_has_strokes_inside_its_box() {
        for ch in '0'..='9' {
            let lines = digit(ch);
            assert!(!lines.is_empty(), "{ch}");
            for line in lines {
                assert!(line.len() >= 2, "{ch}");
                for (x, y) in line {
                    assert!((-0.05..=0.65).contains(&x) && (-0.05..=1.05).contains(&y), "{ch} at {x},{y}");
                }
            }
        }
    }
}
