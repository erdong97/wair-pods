//! The Device battery page: Logitech and Razer wireless devices (and paired Bluetooth
//! devices Windows reports a level for), read by `wair-battery` on a 30-second poll.
//! The poller starts the first time the page is drawn and lives for the run; the page
//! reads its latest snapshot each frame and the refresh button asks for a scan now.

use std::sync::OnceLock;
use std::time::Duration;

use rune::{El, TextStyle, col, row, text};

use super::{group, texts};
use crate::i18n::t;
use crate::ui::{self, Pal, blue, label};
use crate::State;
use wair_battery::{Access, DeviceBattery, InterfaceDiag, Link, Poller};

static POLLER: OnceLock<Poller> = OnceLock::new();

fn poller() -> &'static Poller {
    POLLER.get_or_init(|| Poller::start(Duration::from_secs(30)))
}

/// Starts polling ahead of the first visit (the tray entry), so the page is warm.
pub fn warm() {
    let _ = poller();
}

fn link_label(link: Link) -> String {
    match link {
        Link::Receiver(Some(slot)) => format!("{} {slot}", t("battery.receiverSlot")),
        Link::Receiver(None) => t("battery.receiver"),
        Link::Bluetooth => t("battery.bluetooth"),
        Link::Usb => t("battery.usb"),
    }
}

fn device_row(device: &DeviceBattery) -> El {
    let percent = device.percent.map_or_else(|| "—".to_string(), |p| format!("{p}%"));
    let low = device.is_low(20);
    let mut desc = format!("{} · {}", device.brand.label(), link_label(device.link));
    if device.charging == Some(true) {
        desc.push_str(" · ");
        desc.push_str(&t("battery.stateCharging"));
    } else if low {
        desc.push_str(" · ");
        desc.push_str(&t("battery.stateLow"));
    }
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

fn access_label(access: Access) -> String {
    match access {
        Access::ReadWrite => t("battery.diagReadWrite"),
        Access::ReadOnly => t("battery.diagReadOnly"),
        Access::ZeroAccess => t("battery.diagZeroAccess"),
        Access::Failed => t("battery.diagFailed"),
    }
}

/// One diagnostic row: which interface it is, then what happened when it was queried.
/// This is what makes an empty device list explainable instead of a blank page.
fn diag_row(index: usize, diag: &InterfaceDiag) -> El {
    let ids = match (diag.vendor_id, diag.product_id) {
        (Some(vid), Some(pid)) => format!("{vid:04X}:{pid:04X}"),
        _ => "—".to_string(),
    };
    let title = if diag.product.is_empty() { ids.clone() } else { format!("{} · {ids}", diag.product) };
    let mut desc = format!(
        "usage {:04X}:{:04X} · in/out/feature {}/{}/{} · {}",
        diag.usage_page,
        diag.usage,
        diag.input_len,
        diag.output_len,
        diag.feature_len,
        access_label(diag.access)
    );
    for note in &diag.notes {
        desc.push('\n');
        desc.push_str(note);
    }
    row()
        .key(format!("battery-diag-{index}"))
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(12.0)
        .child(texts(&title, Some(&desc)))
}

pub fn battery(p: &Pal) -> Vec<El> {
    let snap = poller().snapshot();
    let mut out = Vec::new();
    if snap.devices.is_empty() {
        let body = if snap.scanning || snap.scanned_at.is_none() {
            t("battery.scanning")
        } else {
            t("battery.empty")
        };
        out.extend(group(
            "battery-empty",
            None,
            vec![row().key("battery-empty-row").w_full().px(16.0).py(14.0).child(texts(&body, None))],
            p,
        ));
    } else {
        let rows: Vec<El> = snap.devices.iter().map(device_row).collect();
        out.extend(group("battery-devices", Some("battery.title"), rows, p));
    }
    if snap.scanned_at.is_some() {
        let rows: Vec<El> = snap.diagnostics.iter().enumerate().map(|(i, d)| diag_row(i, d)).collect();
        if rows.is_empty() {
            out.extend(group(
                "battery-diag",
                Some("battery.diagTitle"),
                vec![row().key("battery-diag-empty").w_full().px(16.0).py(14.0).child(texts(&t("battery.diagEmpty"), None))],
                p,
            ));
        } else {
            out.extend(group("battery-diag", Some("battery.diagTitle"), rows, p));
        }
    }
    let refresh = ui::subtle("battery-refresh", &t("battery.refresh"), p)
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
