//! One tray icon per wireless device, with its charge drawn on the icon as a number
//! (the way dedicated battery monitors do it), beside the AirPods tray icon.
//!
//! Data comes from the device-battery page's 30-second poller
//! (`pages::battery_devices`); this module only reconciles icons against its latest
//! snapshot on a 5-second tick, so a manual refresh on the page and a taskbar theme
//! change show up promptly without a second scan. Devices that report no percentage
//! get no icon: a "?" would say nothing the page does not, and the icon's whole point
//! is the number. When a device disappears (or stops reporting a level) its `Tray`
//! is dropped, which removes the icon.
//!
//! Threading: on Windows each rune `Tray` owns a thread and a hidden window, and
//! `Tray::new`/`set_icon`/`set_tooltip`/`set_menu`/drop may run on any thread (the
//! setters post to the tray's own thread), so the reconcile thread creates, updates
//! and drops icons directly; only opening the window goes through the `AppHandle`.
//! The spec id is unused by the Windows backend (icons are told apart by window
//! handle), but a stable per-device id is passed anyway for the platforms that read
//! it. Rune has no balloon/toast notification API on the tray (and a Windows toast
//! would need unsafe code this crate forbids, or a new `wair-win` helper), so a
//! low-battery reminder flashes the device's icon inverted for a minute and puts
//! the reminder text in its tooltip; the amber/red number stays after that.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use rune::{AppHandle, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};
use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::i18n::{t, tf};
use crate::{Page, State, command, pages};
use wair_battery::DeviceBattery;

/// How often the reconcile thread looks at the poller's snapshot. The poller itself
/// scans every 30 s; the shorter tick only picks up manual refreshes and theme flips.
const TICK: Duration = Duration::from_secs(5);

/// At or under this (and not charging) the number turns amber; at or under
/// `CRITICAL` it turns red. Matches the page's low threshold of 20.
const LOW: u8 = 20;
const CRITICAL: u8 = 10;

/// How long a low-battery reminder flashes the icon and holds the tooltip.
const ALERT_FOR: Duration = Duration::from_secs(60);

/// What an icon depends on; it is redrawn only when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Look {
    percent: u8,
    charging: bool,
    /// For a light taskbar.
    light: bool,
    /// The inverted flash frame of a low-battery reminder.
    alert: bool,
}

/// A device's identity across scans. Two devices with the same name and product id
/// (a pair of identical receivers) are told apart by their order in the snapshot.
type Key = (String, Option<u16>, usize);

struct Entry {
    tray: Option<Tray>,
    look: Option<Look>,
    tooltip: String,
    /// The menu's labels, so a language change rebuilds it.
    menu: (String, String),
    /// Creation already failed once and was logged; retries stay quiet.
    warned: bool,
    /// A low-battery reminder is flashing until this instant, with this tooltip.
    alert_until: Option<Instant>,
    alert_text: String,
}

/// Starts the battery poller and the reconcile thread. Called once from `main`'s
/// `on_ready` for real runs (not `--demo`/`--snap`), so the icons are resident from
/// launch, including `--startup` runs with no window.
pub fn start(app: AppHandle<State>) {
    pages::warm_battery();
    let spawned = std::thread::Builder::new().name("wair-battery-tray".into()).spawn(move || {
        let mut entries: HashMap<Key, Entry> = HashMap::new();
        let mut tick = 0u64;
        loop {
            reconcile(&app, &mut entries, tick);
            tick = tick.wrapping_add(1);
            std::thread::sleep(TICK);
        }
    });
    if let Err(e) = spawned {
        log::warn!("battery tray thread not started: {e}");
    }
}

fn reconcile(app: &AppHandle<State>, entries: &mut HashMap<Key, Entry>, tick: u64) {
    let devices = pages::battery_devices();
    let light = wair_win::theme::taskbar_uses_light();
    let menu = (t("battery.title"), t("tray.quit"));

    let mut wanted: Vec<(Key, &DeviceBattery, u8)> = Vec::new();
    let mut seen: HashMap<(String, Option<u16>), usize> = HashMap::new();
    for device in &devices {
        let Some(percent) = device.percent else { continue };
        let nth = seen.entry((device.name.clone(), device.product_id)).or_default();
        wanted.push(((device.name.clone(), device.product_id, *nth), device, percent.min(100)));
        *nth += 1;
    }

    // Gone devices lose their icon: dropping the `Tray` removes it.
    entries.retain(|key, _| wanted.iter().any(|(k, ..)| k == key));

    for (key, ..) in &wanted {
        entries.entry(key.clone()).or_insert_with(|| Entry {
            tray: None,
            look: None,
            tooltip: String::new(),
            menu: (String::new(), String::new()),
            warned: false,
            alert_until: None,
            alert_text: String::new(),
        });
    }
    // The one call site for the reminder state machine: each reminder is returned
    // exactly once, and lands on the named device's icon as a minute of flashing.
    for alert in pages::low_battery_alerts() {
        let text = tf("battery.lowAlert", &[("name", &alert.name), ("pct", &alert.percent.to_string())]);
        log::warn!("low battery: {text}");
        if let Some(entry) = entries.iter_mut().find(|(key, _)| key.0 == alert.name).map(|(_, e)| e) {
            entry.alert_until = Some(Instant::now() + ALERT_FOR);
            entry.alert_text = text.chars().take(127).collect();
        }
    }

    for (key, device, percent) in wanted {
        let entry = entries.get_mut(&key).expect("entry ensured above");
        // Charging (or a level back above low) ends the reminder early.
        if device.charging == Some(true) || percent > LOW {
            entry.alert_until = None;
        }
        let alerting = entry.alert_until.is_some_and(|until| Instant::now() < until);
        if !alerting {
            entry.alert_until = None;
        }
        let look = Look {
            percent,
            charging: device.charging == Some(true),
            light,
            // Alternate inverted and normal frames, one per tick.
            alert: alerting && tick % 2 == 0,
        };
        let tooltip = if alerting { entry.alert_text.clone() } else { tooltip(device, percent) };
        if entry.tray.is_none() {
            match Tray::new(
                TraySpec::new(tray_id(&key), device.name.clone(), icon(look))
                    .tooltip(tooltip.clone())
                    .menu(menu_items(&menu)),
                handler(app.clone()),
            ) {
                Ok(tray) => {
                    entry.tray = Some(tray);
                    entry.look = Some(look);
                    entry.tooltip = tooltip.clone();
                    entry.menu = menu.clone();
                }
                Err(e) => {
                    if !entry.warned {
                        log::warn!("battery tray icon for {} not created: {e:?}", device.name);
                        entry.warned = true;
                    }
                    continue;
                }
            }
        }
        let Some(tray) = entry.tray.as_ref() else { continue };
        if entry.look != Some(look) {
            match tray.set_icon(icon(look)) {
                Ok(()) => entry.look = Some(look),
                Err(e) => log::warn!("battery tray icon for {} not updated: {e:?}", device.name),
            }
        }
        if entry.tooltip != tooltip {
            tray.set_tooltip(tooltip.clone());
            entry.tooltip = tooltip;
        }
        if entry.menu != menu {
            tray.set_menu(menu_items(&menu));
            entry.menu = menu.clone();
        }
    }
}

/// A stable, unique spec id per device. Windows ignores it (the icon's identity is
/// its hidden window), so the overflow-area pinning choice does not survive a
/// restart; Linux/macOS read it, hence the hash of the device key rather than a
/// counter that would shuffle between runs.
fn tray_id(key: &Key) -> String {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    format!("org.wair-pods.battery.{:016x}", hasher.finish())
}

fn menu_items(labels: &(String, String)) -> Vec<TrayItem> {
    vec![
        TrayItem::action("battery", labels.0.clone()),
        TrayItem::Separator,
        TrayItem::action("quit", labels.1.clone()),
    ]
}

/// Left click (and the menu's first item) opens the main window on the device
/// battery page, as the AirPods tray's "battery" item does; quit mirrors it too.
fn handler(app: AppHandle<State>) -> impl Fn(TrayEvent) + Send + Sync + 'static {
    move |event| match event {
        TrayEvent::Activate { .. } => open_battery(&app),
        TrayEvent::Menu(id) => match id.as_str() {
            "battery" => open_battery(&app),
            "quit" => {
                command(|c| c.stop());
                app.quit();
            }
            _ => {}
        },
        _ => {}
    }
}

fn open_battery(app: &AppHandle<State>) {
    pages::warm_battery();
    app.update(|s, _| s.page = Page::Battery);
    app.open();
}

/// "Name\n85% · Charging" (the state only when charging or low); earbuds with
/// per-bud levels append them ("75% · Left 80% · Right 75% · Case 40%", the
/// headline staying the weaker bud). Cut to the 127 characters Windows shows,
/// like `tray_glyph::for_snapshot` — a very long device name can still push
/// the tail past the cut, as before.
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
    format!("{}\n{line}", device.name).chars().take(127).collect()
}

// ---- drawing ----------------------------------------------------------------------------------

/// Every size Windows may pick for the tray at 100 to 300 % scaling (as
/// `tray_glyph`); the number is drawn per size, never scaled from one bitmap.
const SIZES: [u32; 6] = [16, 20, 24, 32, 40, 48];

fn icon(look: Look) -> TrayIcon {
    let mut sizes = SIZES.iter();
    let first = *sizes.next().unwrap_or(&16);
    sizes.fold(TrayIcon::rgba(first, first, render(look, first)), |icon, &s| {
        icon.with_rgba(s, s, render(look, s))
    })
}

/// The number's colour: green while charging, red at `CRITICAL` or under, amber at
/// `LOW` or under, else the taskbar's ink. Charging wins over low: it is recovering.
fn ink(look: Look) -> Color {
    let c = Color::from_rgba8;
    match (look.light, look.charging, look.percent) {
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

/// The icon at `size` px, as straight RGBA rows: the percentage as large as fits
/// (100 is three digits, so smaller), over a level bar whose filled share is the
/// charge. While charging both turn green; the tooltip spells the state out.
fn render(look: Look, size: u32) -> Vec<u8> {
    let Some(mut pixmap) = Pixmap::new(size, size) else { return Vec::new() };
    let s = size as f32;
    let state = ink(look);
    // The alert frame inverts: the state colour fills the icon, digits go contrast.
    let color = if look.alert {
        if look.percent <= CRITICAL { Color::WHITE } else { Color::from_rgba8(0x1B, 0x1B, 0x1B, 255) }
    } else {
        state
    };
    if look.alert {
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, s, s) {
            pixmap.fill_rect(rect, &paint(state), Transform::identity(), None);
        }
    }
    let text = look.percent.to_string();

    // Digits occupy the top ~78 %; the bar sits under them.
    let digit_w = 0.6;
    let gap = 0.18;
    let units = text.len() as f32 * digit_w + (text.len() - 1) as f32 * gap;
    // Leave room for the stroke's half width so nothing clips at the edges.
    let scale = (s * 0.9 / units).min(s * 0.74);
    let width = units * scale;
    let x0 = (s - width) / 2.0;
    let y0 = (s * 0.78 - scale) / 2.0;
    let stroke = Stroke {
        width: (scale * 0.15).clamp(1.2, s * 0.14),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    for (i, ch) in text.chars().enumerate() {
        let dx = x0 + i as f32 * (digit_w + gap) * scale;
        for line in digit(ch) {
            let mut pb = PathBuilder::new();
            for (j, &(x, y)) in line.iter().enumerate() {
                let (px, py) = (dx + x * scale, y0 + y * scale);
                if j == 0 { pb.move_to(px, py) } else { pb.line_to(px, py) }
            }
            if let Some(path) = pb.finish() {
                pixmap.stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
            }
        }
    }

    // The level bar: a faint track the full width, filled to the charge.
    let bar_h = (s * 0.1).max(1.5);
    let bar_y = s - bar_h - s * 0.04;
    let track = if look.alert {
        if look.percent <= CRITICAL { Color::from_rgba8(255, 255, 255, 89) } else { Color::from_rgba8(0, 0, 0, 89) }
    } else if look.light {
        Color::from_rgba8(0, 0, 0, 41)
    } else {
        Color::from_rgba8(255, 255, 255, 61)
    };
    if let Some(rect) = Rect::from_xywh(s * 0.04, bar_y, s * 0.92, bar_h) {
        pixmap.fill_rect(rect, &paint(track), Transform::identity(), None);
    }
    let fill_w = s * 0.92 * f32::from(look.percent) / 100.0;
    if fill_w > 0.0 {
        if let Some(rect) = Rect::from_xywh(s * 0.04, bar_y, fill_w.max(bar_h), bar_h) {
            pixmap.fill_rect(rect, &paint(color), Transform::identity(), None);
        }
    }
    pixmap.take_demultiplied()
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

/// One digit as stroke polylines in a 0.6 × 1 box. Hand-drawn paths rather than a
/// font: at 16 px a two-digit number gets ~7 px per digit, and these strokes stay
/// open where a scaled font would clog.
fn digit(ch: char) -> Vec<Vec<(f32, f32)>> {
    match ch {
        '0' => vec![arc(0.3, 0.5, 0.27, 0.47, -90.0, 270.0)],
        '1' => vec![vec![(0.1, 0.2), (0.32, 0.02), (0.32, 0.98)], vec![(0.1, 0.98), (0.52, 0.98)]],
        '2' => {
            // Over the top (through 270 degrees, y down), then the diagonal down.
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
            // Down the left side from the top right, into the bottom oval.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn look(percent: u8, charging: bool, light: bool) -> Look {
        Look { percent, charging, light, alert: false }
    }

    #[test]
    fn every_size_renders_a_full_bitmap_with_ink() {
        for percent in [0, 5, 9, 10, 20, 21, 85, 99, 100] {
            for charging in [false, true] {
                for light in [false, true] {
                    for size in SIZES {
                        let px = render(look(percent, charging, light), size);
                        assert_eq!(px.len(), (size * size * 4) as usize, "{percent}% at {size}px");
                        assert!(
                            px.chunks(4).any(|p| p[3] == 255),
                            "{percent}% at {size}px has an opaque pixel"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn different_levels_draw_differently() {
        // Including the digit-count changes 9 -> 10 and 99 -> 100.
        for (a, b) in [(9, 10), (42, 43), (85, 86), (99, 100)] {
            assert_ne!(render(look(a, false, false), 16), render(look(b, false, false), 16), "{a} vs {b}");
        }
    }

    #[test]
    fn state_colours() {
        // Charging is green even when low; critical red; low amber; normal ink.
        assert_eq!(ink(look(5, true, false)), Color::from_rgba8(0x30, 0xD1, 0x58, 255));
        assert_eq!(ink(look(10, false, false)), Color::from_rgba8(0xFF, 0x45, 0x3A, 255));
        assert_eq!(ink(look(20, false, false)), Color::from_rgba8(0xFF, 0x9F, 0x0A, 255));
        assert_eq!(ink(look(21, false, false)), Color::from_rgba8(255, 255, 255, 255));
        assert_eq!(ink(look(21, false, true)), Color::from_rgba8(0x1B, 0x1B, 0x1B, 255));
        // The rendered pixels carry the colour, not just the helper.
        let px = render(look(5, false, false), 32);
        assert!(px.chunks(4).any(|p| p[0] == 0xFF && p[1] == 0x45 && p[2] == 0x3A && p[3] == 255));
    }

    #[test]
    fn the_alert_frame_inverts() {
        let normal = render(look(8, false, false), 16);
        let alert = render(Look { alert: true, ..look(8, false, false) }, 16);
        assert_ne!(normal, alert);
        // The corner is transparent normally, filled with the state colour on alert.
        assert_eq!(normal[3], 0);
        assert_eq!(&alert[0..4], &[0xFF, 0x45, 0x3A, 255]);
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

    #[test]
    fn tray_ids_are_stable_and_distinct() {
        let a = ("MX Master 3S".to_string(), Some(0xB034), 0);
        let b = ("MX Master 3S".to_string(), Some(0xB034), 1);
        assert_eq!(tray_id(&a), tray_id(&a.clone()));
        assert_ne!(tray_id(&a), tray_id(&b));
        assert!(tray_id(&a).starts_with("org.wair-pods.battery."));
    }
}
