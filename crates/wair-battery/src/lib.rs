//! Battery levels of the wireless devices around the AirPods: Logitech (HID++ over a
//! Unifying/Bolt/LIGHTSPEED receiver or direct Bluetooth), Razer (its 90-byte HID report
//! protocol) and, as a fallback, paired Bluetooth devices Windows itself reports a level for.
//!
//! Protocols are implemented from their public specifications (Logitech HID++ 2.0 feature
//! documentation; Razer's report layout as documented by the open-source community). No code
//! from other battery tools is used.
//!
//! [`scan`] does one pass and returns what answered; [`Poller`] repeats it on a thread and
//! keeps the latest list for the interface. Everything Windows-specific is behind `cfg`;
//! the protocol codecs are plain byte work and unit-tested on any platform.

pub mod logitech;
pub mod razer;

#[cfg(windows)]
pub mod batteryhub;
#[cfg(windows)]
mod bluetooth;
#[cfg(windows)]
mod hid;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Who made the device, as far as the reader that found it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brand {
    Logitech,
    Razer,
    Bluetooth,
    /// A standard HID battery-strength value, vendor unknown.
    Generic,
}

impl Brand {
    pub fn label(self) -> &'static str {
        match self {
            Brand::Logitech => "Logitech",
            Brand::Razer => "Razer",
            Brand::Bluetooth => "Bluetooth",
            Brand::Generic => "HID",
        }
    }
}

/// How the device reaches the PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// Through a USB receiver (the value is the receiver slot, when known).
    Receiver(Option<u8>),
    /// Direct Bluetooth pairing.
    Bluetooth,
    /// Wired USB (charging cable) or unknown.
    Usb,
}

/// One device's battery reading.
#[derive(Clone, Debug)]
pub struct DeviceBattery {
    /// Display name: the HID product string, a known model name, or a generic label.
    pub name: String,
    pub brand: Brand,
    pub link: Link,
    /// Charge in percent, when the device reported one.
    pub percent: Option<u8>,
    /// `Some(true)` while charging (or full on the cable), `Some(false)` discharging,
    /// `None` when the protocol did not say.
    pub charging: Option<bool>,
    /// USB product id, when the reader knows it (diagnostics for unknown models).
    pub product_id: Option<u16>,
    pub updated: SystemTime,
}

impl DeviceBattery {
    /// Low-battery check for the reminder layer: at or under `threshold` percent and not
    /// charging. The interface decides whether and how often to remind.
    pub fn is_low(&self, threshold: u8) -> bool {
        self.charging != Some(true) && self.percent.is_some_and(|p| p <= threshold)
    }
}

/// First low-battery reminder tier: remind once at or under this percent.
pub const LOW_BATTERY_PERCENT: u8 = 20;
/// Second reminder tier: remind once more at or under this percent.
pub const CRITICAL_BATTERY_PERCENT: u8 = 10;
/// A device must climb back above this percent (or charge) before it can remind again,
/// so a reading hovering around a tier does not nag on every scan.
pub const LOW_BATTERY_RESET_PERCENT: u8 = 25;

/// One low-battery reminder to show, produced by [`LowBatteryWatcher::check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LowBatteryAlert {
    pub name: String,
    pub percent: u8,
}

/// The low-battery reminder state machine: each device reminds once at
/// [`LOW_BATTERY_PERCENT`] and once more at [`CRITICAL_BATTERY_PERCENT`], never repeats
/// a tier, stays quiet while charging, and re-arms after charging or climbing back
/// above [`LOW_BATTERY_RESET_PERCENT`]. A device that disappears from the list is
/// forgotten, so it can remind again if it comes back low.
///
/// Feed it every scan's device list; it returns only the reminders that are due now.
/// Devices are told apart by name, brand and product id, so two identical models with
/// the same reported name share one reminder state.
#[derive(Default)]
pub struct LowBatteryWatcher {
    /// Device key -> the lowest tier already reminded (20 or 10).
    reminded: HashMap<String, u8>,
}

impl LowBatteryWatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&mut self, devices: &[DeviceBattery]) -> Vec<LowBatteryAlert> {
        let present: HashSet<String> = devices.iter().map(device_key).collect();
        self.reminded.retain(|key, _| present.contains(key));
        let mut alerts = Vec::new();
        for device in devices {
            let key = device_key(device);
            if device.charging == Some(true) {
                self.reminded.remove(&key);
                continue;
            }
            let Some(percent) = device.percent else { continue };
            if percent > LOW_BATTERY_RESET_PERCENT {
                self.reminded.remove(&key);
                continue;
            }
            let tier = if percent <= CRITICAL_BATTERY_PERCENT {
                CRITICAL_BATTERY_PERCENT
            } else if percent <= LOW_BATTERY_PERCENT {
                LOW_BATTERY_PERCENT
            } else {
                continue; // Between the tiers and the reset line: keep the state as is.
            };
            if self.reminded.get(&key).is_none_or(|&done| tier < done) {
                self.reminded.insert(key, tier);
                alerts.push(LowBatteryAlert { name: device.name.clone(), percent });
            }
        }
        alerts
    }

    /// Forgets every device, so the next check can remind from scratch.
    pub fn reset(&mut self) {
        self.reminded.clear();
    }
}

fn device_key(device: &DeviceBattery) -> String {
    format!("{}|{:?}|{:?}", device.name.to_lowercase(), device.brand, device.product_id)
}

/// The process-wide watcher behind [`check_low_battery`].
static LOW_BATTERY_WATCHER: OnceLock<Mutex<LowBatteryWatcher>> = OnceLock::new();

/// Runs the shared [`LowBatteryWatcher`] over one scan's devices and returns the
/// reminders due now (usually none). Call it from one place only — every alert is
/// returned exactly once, so a second caller would steal the first one's reminders.
pub fn check_low_battery(devices: &[DeviceBattery]) -> Vec<LowBatteryAlert> {
    let watcher = LOW_BATTERY_WATCHER.get_or_init(|| Mutex::new(LowBatteryWatcher::new()));
    watcher.lock().unwrap_or_else(|e| e.into_inner()).check(devices)
}

/// How an HID interface could be opened (the fallback ladder in the HID reader).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    ReadOnly,
    ZeroAccess,
    #[default]
    Failed,
}

/// One enumerated HID interface and what happened when it was queried. Kept for every
/// interface, found device or not, so an empty list can explain itself on the page.
#[derive(Clone, Debug, Default)]
pub struct InterfaceDiag {
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub usage_page: u16,
    pub usage: u16,
    pub input_len: usize,
    pub output_len: usize,
    pub feature_len: usize,
    pub product: String,
    pub access: Access,
    /// Per-step outcomes (open failures, query timeouts, error packets, readings).
    pub notes: Vec<String>,
}

/// What one scan pass produced: the devices that answered, plus the diagnostics.
#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub devices: Vec<DeviceBattery>,
    pub diagnostics: Vec<InterfaceDiag>,
}

/// One pass over every reader. Devices that do not answer are simply absent; a reader that
/// fails outright logs and contributes nothing, so the list is best-effort by design.
pub fn scan() -> ScanResult {
    #[cfg(windows)]
    {
        let (mut devices, mut diagnostics) = hid::scan_hid();
        // The vendored BatteryHub driver chain covers far more brands than the
        // readers above; its readings win, ours fill gaps it missed.
        let hub = batteryhub_devices();
        diagnostics.push(InterfaceDiag {
            product: "BatteryHub drivers".to_string(),
            notes: vec![format!("{} device(s) reported", hub.len())],
            ..Default::default()
        });
        for device in hub {
            let duplicate = devices.iter().any(|d| {
                d.name.eq_ignore_ascii_case(&device.name)
                    || (device.product_id.is_some() && d.product_id == device.product_id && d.brand == device.brand)
            });
            if duplicate {
                devices.retain(|d| !d.name.eq_ignore_ascii_case(&device.name));
            }
            devices.push(device);
        }
        let (bluetooth, bluetooth_diag) = bluetooth::scan_bluetooth(&devices);
        devices.extend(bluetooth);
        diagnostics.push(bluetooth_diag);
        devices.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        ScanResult { devices, diagnostics }
    }
    #[cfg(not(windows))]
    {
        ScanResult::default()
    }
}

/// The latest scan, refreshed on a background thread.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub devices: Vec<DeviceBattery>,
    pub diagnostics: Vec<InterfaceDiag>,
    /// When the last scan finished; `None` before the first one.
    pub scanned_at: Option<Instant>,
    pub scanning: bool,
}

/// Polls [`scan`] every `interval` (30 s by default in the app) on its own thread.
/// Dropping the poller stops the thread at the next wake-up.
pub struct Poller {
    snapshot: Arc<Mutex<Snapshot>>,
    stop: Arc<Mutex<bool>>,
    wake: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl Poller {
    pub fn start(interval: Duration) -> Poller {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let stop = Arc::new(Mutex::new(false));
        let wake = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (snap, stop_flag, wake_flag) = (snapshot.clone(), stop.clone(), wake.clone());
        std::thread::Builder::new()
            .name("wair-battery".into())
            .spawn(move || loop {
                {
                    let mut s = snap.lock().unwrap_or_else(|e| e.into_inner());
                    s.scanning = true;
                }
                let result = scan();
                {
                    let mut s = snap.lock().unwrap_or_else(|e| e.into_inner());
                    s.devices = result.devices;
                    s.diagnostics = result.diagnostics;
                    s.scanned_at = Some(Instant::now());
                    s.scanning = false;
                }
                // Sleep until the interval passes, a refresh is asked for, or we stop.
                let (lock, cvar) = &*wake_flag;
                let mut asked = lock.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = Instant::now() + interval;
                while !*asked && Instant::now() < deadline {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let (guard, _) = cvar.wait_timeout(asked, left).unwrap_or_else(|e| e.into_inner());
                    asked = guard;
                }
                *asked = false;
                drop(asked);
                if *stop_flag.lock().unwrap_or_else(|e| e.into_inner()) {
                    break;
                }
            })
            .expect("battery poller thread");
        Poller { snapshot, stop, wake }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Asks for a scan now instead of at the next interval.
    pub fn refresh(&self) {
        let (lock, cvar) = &*self.wake;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.refresh();
    }
}

/// One pass of the vendored BatteryHub driver chain, mapped onto our model.
/// AirPods entries are dropped: wair-pods itself owns those (the broadcast
/// reader would also fight the service's adapter takeover for the same buds).
#[cfg(windows)]
fn batteryhub_devices() -> Vec<DeviceBattery> {
    use batteryhub::device::DeviceKind;
    batteryhub::device::poll_all_devices()
        .into_iter()
        .filter(|s| s.connected && !s.name.to_lowercase().contains("airpods"))
        .map(|s| {
            let brand = match s.vid {
                0x046D => Brand::Logitech,
                0x1532 => Brand::Razer,
                _ if s.via.to_lowercase().contains("bluetooth") => Brand::Bluetooth,
                _ => Brand::Generic,
            };
            let link = if s.via.to_lowercase().contains("bluetooth") {
                Link::Bluetooth
            } else if s.via.to_lowercase().contains("receiver") {
                Link::Receiver(None)
            } else {
                Link::Usb
            };
            let mut name = s.name.clone();
            if !s.detail.is_empty() {
                name = format!("{name} ({})", s.detail);
            } else if !s.level_text.is_empty() && s.percent < 0 {
                name = format!("{name} ({})", s.level_text);
            }
            let _ = s.kind == DeviceKind::Other;
            DeviceBattery {
                name,
                brand,
                link,
                percent: (0..=100).contains(&s.percent).then_some(s.percent as u8),
                charging: Some(s.charging || s.full),
                product_id: s.hw.map(|(_, pid)| pid),
                updated: SystemTime::now(),
            }
        })
        .collect()
}

#[cfg(test)]
mod low_battery_tests {
    use super::*;

    fn device(name: &str, percent: Option<u8>, charging: Option<bool>) -> DeviceBattery {
        DeviceBattery {
            name: name.to_string(),
            brand: Brand::Logitech,
            link: Link::Receiver(None),
            percent,
            charging,
            product_id: Some(0xC539),
            updated: SystemTime::now(),
        }
    }

    fn at(percent: u8) -> Vec<DeviceBattery> {
        vec![device("Mouse", Some(percent), Some(false))]
    }

    #[test]
    fn reminds_once_per_tier() {
        let mut w = LowBatteryWatcher::new();
        assert!(w.check(&at(50)).is_empty());
        assert!(w.check(&at(21)).is_empty());
        assert_eq!(w.check(&at(20)), vec![LowBatteryAlert { name: "Mouse".into(), percent: 20 }]);
        assert!(w.check(&at(19)).is_empty());
        assert!(w.check(&at(11)).is_empty());
        assert_eq!(w.check(&at(10)), vec![LowBatteryAlert { name: "Mouse".into(), percent: 10 }]);
        assert!(w.check(&at(9)).is_empty());
        assert!(w.check(&at(10)).is_empty());
    }

    #[test]
    fn straight_to_critical_reminds_once_not_twice() {
        let mut w = LowBatteryWatcher::new();
        assert_eq!(w.check(&at(8)).len(), 1);
        // Climbing back into the 20 tier does not remind again.
        assert!(w.check(&at(15)).is_empty());
        assert!(w.check(&at(9)).is_empty());
    }

    #[test]
    fn re_arms_only_above_the_reset_line() {
        let mut w = LowBatteryWatcher::new();
        assert_eq!(w.check(&at(20)).len(), 1);
        assert!(w.check(&at(23)).is_empty());
        assert!(w.check(&at(19)).is_empty(), "hovering under the reset line must not re-remind");
        assert!(w.check(&at(25)).is_empty());
        assert!(w.check(&at(20)).is_empty(), "exactly 25 does not re-arm");
        assert!(w.check(&at(26)).is_empty());
        assert_eq!(w.check(&at(20)).len(), 1, "above 25 re-arms");
    }

    #[test]
    fn charging_is_quiet_and_re_arms() {
        let mut w = LowBatteryWatcher::new();
        assert_eq!(w.check(&at(18)).len(), 1);
        let charging = vec![device("Mouse", Some(18), Some(true))];
        assert!(w.check(&charging).is_empty());
        // Unplugged still low: the charge reset the tier, so it reminds again.
        assert_eq!(w.check(&at(18)).len(), 1);
        // A device first seen charging low never reminds until it discharges low.
        let mut w = LowBatteryWatcher::new();
        assert!(w.check(&vec![device("Mouse", Some(5), Some(true))]).is_empty());
        assert_eq!(w.check(&at(5)).len(), 1);
    }

    #[test]
    fn disappearing_forgets_the_device() {
        let mut w = LowBatteryWatcher::new();
        assert_eq!(w.check(&at(15)).len(), 1);
        assert!(w.check(&[]).is_empty());
        assert_eq!(w.check(&at(15)).len(), 1);
    }

    #[test]
    fn unknown_percent_never_reminds_and_keeps_state() {
        let mut w = LowBatteryWatcher::new();
        assert!(w.check(&vec![device("Mouse", None, None)]).is_empty());
        assert_eq!(w.check(&at(15)).len(), 1);
        assert!(w.check(&vec![device("Mouse", None, None)]).is_empty());
        assert!(w.check(&at(15)).is_empty(), "an unknown reading must not reset the tier");
    }

    #[test]
    fn devices_are_tracked_independently() {
        let mut w = LowBatteryWatcher::new();
        let both = vec![
            device("Mouse", Some(15), Some(false)),
            device("Keyboard", Some(15), None), // charging unknown still reminds
        ];
        let alerts = w.check(&both);
        assert_eq!(alerts.len(), 2);
        assert!(w.check(&both).is_empty());
        // Only the keyboard drops to critical: only it reminds again.
        let dropped = vec![
            device("Mouse", Some(15), Some(false)),
            device("Keyboard", Some(10), None),
        ];
        assert_eq!(w.check(&dropped), vec![LowBatteryAlert { name: "Keyboard".into(), percent: 10 }]);
    }

    #[test]
    fn shared_watcher_returns_each_alert_once() {
        let devices = vec![device("Shared watcher test device", Some(12), Some(false))];
        assert_eq!(check_low_battery(&devices).len(), 1);
        assert!(check_low_battery(&devices).is_empty());
        assert!(check_low_battery(&[]).is_empty()); // clear the shared state again
    }
}
