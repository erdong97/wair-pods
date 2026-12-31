//! The Device battery page: Logitech and Razer wireless devices (and paired Bluetooth
//! devices Windows reports a level for), read by `wair-battery` on a 30-second poll.
//! The poller starts the first time the page is drawn and lives for the run; the page
//! reads its latest snapshot each frame and the refresh button asks for a scan now.
//!
//! The low-battery reminder state machine lives in `wair_battery`
//! ([`wair_battery::check_low_battery`]); [`low_battery_alerts`] is the thin wrapper
//! the tray side calls on its tick to get the reminders due now.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use rune::{El, TextStyle, col, row, text};

use super::{group, texts};
use crate::i18n::{t, tf};
use crate::ui::{self, Pal, blue, label};
use crate::State;
use wair_battery::{DeviceBattery, Link, Poller};

pub use wair_battery::LowBatteryAlert;

static POLLER: OnceLock<Poller> = OnceLock::new();

fn poller() -> &'static Poller {
    POLLER.get_or_init(|| Poller::start(Duration::from_secs(30)))
}

/// Starts polling ahead of the first visit (the tray entry), so the page is warm.
pub fn warm() {
    let _ = poller();
}

/// The latest scan's devices, for the tray tooltip and the reminder check.
pub fn devices() -> Vec<DeviceBattery> {
    poller().snapshot().devices
}

/// Low-battery reminders due from the latest scan (usually none; each reminder is
/// returned exactly once). Call from one place only, e.g. the tray tick.
pub fn low_battery_alerts() -> Vec<LowBatteryAlert> {
    wair_battery::check_low_battery(&devices())
}

fn link_label(link: Link) -> String {
    match link {
        Link::Receiver(Some(slot)) => format!("{} {slot}", t("battery.receiverSlot")),
        Link::Receiver(None) => t("battery.receiver"),
        Link::Bluetooth => t("battery.bluetooth"),
        Link::Usb => t("battery.usb"),
    }
}

/// The charging state in words, when the reader reported one. `charging` folds
/// "full on the cable" into `Some(true)` (see `wair_battery`), so full is only
/// claimed at a reported 100%; an unknown state says nothing rather than guessing.
fn state_label(device: &DeviceBattery) -> Option<String> {
    match device.charging {
        Some(true) if device.percent == Some(100) => Some(t("battery.stateFull")),
        Some(true) => Some(t("battery.stateCharging")),
        Some(false) if device.is_low(wair_battery::LOW_BATTERY_PERCENT) => Some(t("battery.stateLow")),
        Some(false) => Some(t("battery.stateNotCharging")),
        None if device.is_low(wair_battery::LOW_BATTERY_PERCENT) => Some(t("battery.stateLow")),
        None => None,
    }
}

/// How long ago this reading was taken ("updated just now", "updated 2 min ago").
fn updated_label(updated: SystemTime) -> String {
    let secs = SystemTime::now().duration_since(updated).map_or(0, |d| d.as_secs());
    if secs < 60 {
        t("battery.updatedJustNow")
    } else if secs < 3600 {
        tf("battery.updatedMinutesAgo", &[("n", &(secs / 60).to_string())])
    } else {
        tf("battery.updatedHoursAgo", &[("n", &(secs / 3600).to_string())])
    }
}

fn device_row(device: &DeviceBattery) -> El {
    let percent = device.percent.map_or_else(|| "—".to_string(), |p| format!("{p}%"));
    let low = device.is_low(wair_battery::LOW_BATTERY_PERCENT);
    let mut desc = format!("{} · {}", device.brand.label(), link_label(device.link));
    // True-wireless earbuds: each bud's own level (and the case's) beside the
    // headline percentage, which stays the weaker bud. A bud that did not
    // report shows "—" rather than disappearing, so one-bud use reads clearly.
    if let Some(buds) = device
        .buds
        .and_then(|b| b.summary(&t("battery.left"), &t("battery.right"), &t("battery.case")))
    {
        desc.push_str(" · ");
        desc.push_str(&buds);
    }
    if let Some(state) = state_label(device) {
        desc.push_str(" · ");
        desc.push_str(&state);
    }
    desc.push_str(" · ");
    desc.push_str(&updated_label(device.updated));
    row()
        .key(format!("battery-{}-{:?}", device.name, device.product_id))
        .w_full()
        .min_h(48.0)
        .px(16.0)
        .py(11.0)
        .gap(12.0)
        .center_y()
        .child(texts(&device.name, Some(&desc)))
        .child(
            label(&percent, 17.0, 640.0, if low { ui::amber() } else { blue() }),
        )
}

pub fn battery(p: &Pal) -> Vec<El> {
    let snap = poller().snapshot();
    let mut out = Vec::new();
    if snap.devices.is_empty() {
        let body = if snap.scanning || snap.scanned_at.is_none() {
            t("battery.scanning")
        } else {
            t("battery.devicesEmpty")
        };
        out.extend(group(
            "battery-empty",
            None,
            vec![row().key("battery-empty-row").w_full().px(16.0).py(14.0).child(texts(&body, None))],
            p,
        ));
    } else {
        // Lowest first, so the device that needs charging is at the top;
        // devices without a reading go last. The sort is stable, so equal
        // levels keep the scan's name order.
        let mut devices = snap.devices;
        devices.sort_by_key(|d| d.percent.unwrap_or(u8::MAX));
        let rows: Vec<El> = devices.iter().map(device_row).collect();
        out.extend(group("battery-devices", Some("battery.title"), rows, p));
    }
    let refresh_label = if snap.scanning { t("battery.scanning") } else { t("battery.refresh") };
    let refresh = ui::subtle("battery-refresh", &refresh_label, p)
        .w_full()
        .on_press(|_: &mut State| poller().refresh());
    out.push(col().key("battery-actions").w_full().gap(8.0).child(refresh).child(
        text(t("battery.note"))
            .font(TextStyle::new(12.0, 450.0))
            .color(ui::ink().alpha(0.5))
            .wrap()
            .px(6.0),
    ));
    out
}
