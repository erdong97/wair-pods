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


/// What sort of device it is, for the icon beside its level. The BatteryHub
/// chain reports this directly; the self-written readers infer it from the
/// model name (see [`infer_kind`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeviceKind {
    Mouse,
    Keyboard,
    Earbuds,
    Headset,
    Gamepad,
    Speaker,
    #[default]
    Other,
}

/// Guesses the kind from a display/model name. Deliberately conservative:
/// well-known model families and plain words only, `Other` when unsure —
/// a wrong icon is worse than a generic one. Per-bud levels mean earbuds
/// whatever the name says.
pub fn infer_kind(name: &str, buds: Option<&BudsLevel>) -> DeviceKind {
    if buds.is_some_and(BudsLevel::has_levels) {
        return DeviceKind::Earbuds;
    }
    let n = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&["buds", "earbuds", "airpods", "耳机"]) && !has(&["headset", "headphone"]) {
        // "Buds" alone is earbuds; a headset naming itself buds is rare.
        if has(&["buds", "earbuds", "airpods"]) {
            return DeviceKind::Earbuds;
        }
    }
    if has(&[
        "headset", "headphone", "kraken", "blackshark", "barracuda", "nari", "thresher",
        "arctis", "hyperx cloud", "cloud ", "g pro x", "g733", "g435", "头戴",
    ]) {
        return DeviceKind::Headset;
    }
    if has(&[
        "keyboard", "keys", "keychron", "huntsman", "blackwidow", "deathstalker", "ornata",
        "g915", "g913", "g815", "mx keys", "k380", "k480", "k580", "k780", "k850", "k860",
        "键盘",
    ]) {
        return DeviceKind::Keyboard;
    }
    if has(&[
        "controller", "gamepad", "dualsense", "dualshock", "xbox", "wolverine", "raiju",
        "手柄",
    ]) {
        return DeviceKind::Gamepad;
    }
    if has(&["speaker", "soundbar", "音箱", "音响"]) {
        return DeviceKind::Speaker;
    }
    if has(&[
        "mouse", "mx master", "mx anywhere", "m720", "m590", "m585", "m650", "m750", "m331",
        "m337", "m350", "m220", "g502", "g903", "g900", "g703", "g603", "g304", "g305",
        "g pro wireless", "g pro x superlight", "superlight", "viper", "deathadder",
        "basilisk", "naga", "mamba", "orochi", "atheris", "鼠标",
    ]) {
        return DeviceKind::Mouse;
    }
    DeviceKind::Other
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

/// Per-bud levels of true-wireless earbuds that report each side separately.
/// A side is `None` when that bud did not report (in the case, off, or out of
/// range); `case` is `None` when the charging case reports no level of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudsLevel {
    pub left: Option<u8>,
    pub right: Option<u8>,
    pub left_charging: bool,
    pub right_charging: bool,
    pub case: Option<u8>,
    pub case_charging: bool,
}

impl BudsLevel {
    /// From a driver's raw reading, where a negative level (conventionally -1)
    /// means "not reported" and anything over 100 is bogus; both become `None`.
    /// `case` is the case's raw level and charging state, when it reports one.
    pub fn from_raw(
        left: i32,
        right: i32,
        left_charging: bool,
        right_charging: bool,
        case: Option<(i32, bool)>,
    ) -> BudsLevel {
        let level = |v: i32| (0..=100).contains(&v).then_some(v as u8);
        BudsLevel {
            left: level(left),
            right: level(right),
            left_charging,
            right_charging,
            case: case.and_then(|(v, _)| level(v)),
            case_charging: case.is_some_and(|(_, charging)| charging),
        }
    }

    /// The lower of the reported buds: the level the device as a whole is
    /// judged by (main percentage, low-battery reminders). `None` when
    /// neither bud reported.
    pub fn weaker(&self) -> Option<u8> {
        [self.left, self.right].into_iter().flatten().min()
    }

    /// Whether any part reported a level; an all-`None` reading carries no
    /// information worth a line of its own.
    pub fn has_levels(&self) -> bool {
        self.left.is_some() || self.right.is_some() || self.case.is_some()
    }

    /// "Left 80% · Right 75% · Case 40%" with the caller's localized labels
    /// (a bud that did not report shows "Left —", a charging part gets a ⚡,
    /// the case appears only when it reported). `None` when nothing reported.
    pub fn summary(&self, left: &str, right: &str, case: &str) -> Option<String> {
        if !self.has_levels() {
            return None;
        }
        let side = |label: &str, level: Option<u8>, charging: bool| match level {
            Some(p) => format!("{label} {p}%{}", if charging { "⚡" } else { "" }),
            None => format!("{label} —"),
        };
        let mut parts = vec![
            side(left, self.left, self.left_charging),
            side(right, self.right, self.right_charging),
        ];
        if self.case.is_some() {
            parts.push(side(case, self.case, self.case_charging));
        }
        Some(parts.join(" · "))
    }
}

/// One device's battery reading.
#[derive(Clone, Debug)]
pub struct DeviceBattery {
    /// Display name: the HID product string, a known model name, or a generic label.
    pub name: String,
    pub kind: DeviceKind,
    pub brand: Brand,
    pub link: Link,
    /// Charge in percent, when the device reported one. For earbuds with
    /// per-bud levels this is the lower reported bud (see [`BudsLevel::weaker`]),
    /// so the headline number and the low-battery reminders follow the side
    /// that runs out first.
    pub percent: Option<u8>,
    /// `Some(true)` while charging (or full on the cable), `Some(false)` discharging,
    /// `None` when the protocol did not say.
    pub charging: Option<bool>,
    /// Per-bud levels for true-wireless earbuds that report them; `None` for
    /// everything else (mice, headsets, single-level earbuds).
    pub buds: Option<BudsLevel>,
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
        devices = merge_hub_devices(devices, hub);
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

/// The display name for a BatteryHub reading. A driver `detail` breakdown
/// ("L 80%, R 75%, case 40%") is folded into the name so nothing is lost —
/// except when per-bud levels are present, because the page and the tray
/// tooltip show those properly and the name would only repeat them. A coarse
/// `level_text` ("Low", "Full") is folded in only when there is no numeric
/// level to show instead.
#[cfg(any(windows, test))]
fn hub_display_name(
    name: &str,
    detail: &str,
    level_text: &str,
    percent: i32,
    buds: Option<&BudsLevel>,
) -> String {
    if buds.is_some_and(BudsLevel::has_levels) {
        name.to_string()
    } else if !detail.is_empty() {
        format!("{name} ({detail})")
    } else if !level_text.is_empty() && percent < 0 {
        format!("{name} ({level_text})")
    } else {
        name.to_string()
    }
}

/// The headline percentage for a BatteryHub reading: the lower reported bud
/// when per-bud levels exist (the drivers already report it that way; taking
/// it from the buds keeps the invariant ours), else the driver's own level.
/// When neither bud reported the driver's level stands — some drivers fall
/// back to the case level there.
#[cfg(any(windows, test))]
fn hub_percent(percent: i32, buds: Option<&BudsLevel>) -> Option<u8> {
    if let Some(weaker) = buds.and_then(BudsLevel::weaker) {
        return Some(weaker);
    }
    (0..=100).contains(&percent).then_some(percent as u8)
}

/// Whether a name is one of our readers' placeholders for a device whose real
/// name it could not learn ("Logitech device (receiver slot 1)", "Razer device
/// (PID 00AB)", "HID device (046D:C54D)"). Such an entry cannot be matched to
/// the BatteryHub chain's named entry for the same hardware by name.
#[cfg(any(windows, test))]
fn is_generic_name(name: &str) -> bool {
    name.starts_with("Logitech device")
        || name.starts_with("Razer device (PID ")
        || name.starts_with("HID device (")
}

/// A display name without a trailing parenthetical fold-in: the BatteryHub
/// mapping appends detail/level text ("Buds Pro (L 80%, R 75%)") that the
/// other readers never produce, so name matching compares base names.
#[cfg(any(windows, test))]
fn base_name(name: &str) -> &str {
    match name.rfind(" (") {
        Some(at) if name.ends_with(')') => name[..at].trim_end(),
        _ => name.trim(),
    }
}

/// How close two readings of the same battery may be and still pair a
/// placeholder-named entry with a named one. The two chains read the same
/// hardware seconds apart and round differently, so a point or two of drift
/// is normal; more than that is a different device until proven otherwise.
#[cfg(any(windows, test))]
const GENERIC_PAIR_PERCENT_TOLERANCE: u8 = 2;

#[cfg(any(windows, test))]
fn same_link_class(a: Link, b: Link) -> bool {
    matches!(
        (a, b),
        (Link::Receiver(_), Link::Receiver(_)) | (Link::Bluetooth, Link::Bluetooth) | (Link::Usb, Link::Usb)
    )
}

/// Merges the self-written readers' entries with the BatteryHub chain's,
/// whose readings win. Each hub entry removes at most one of ours, so two
/// real devices of one brand are never collapsed into one:
///
/// 1. Hard match — same base name, or same brand and product id: ours goes.
///    (A Logitech receiver slot carries the receiver's product id, which the
///    hub chain may report for the device behind it; one-for-one removal
///    keeps a mouse-plus-keyboard receiver correct either way.)
/// 2. Placeholder pairing — our entry has only a generic name (a receiver
///    slot, an unknown Razer PID) and the hub entry is named, same brand,
///    same link class, and the levels agree within
///    [`GENERIC_PAIR_PERCENT_TOLERANCE`]: the same hardware read twice, ours
///    goes. Placeholder entries beyond the number of matching hub entries
///    stay — the hub chain missed those devices, and showing them unnamed
///    beats hiding them.
#[cfg(any(windows, test))]
fn merge_hub_devices(mut own: Vec<DeviceBattery>, hub: Vec<DeviceBattery>) -> Vec<DeviceBattery> {
    for device in hub {
        let hard = own.iter().position(|d| {
            base_name(&d.name).eq_ignore_ascii_case(base_name(&device.name))
                || (d.brand == device.brand
                    && d.product_id.is_some()
                    && d.product_id == device.product_id)
        });
        let paired = hard.or_else(|| {
            if is_generic_name(&device.name) {
                return None;
            }
            // Closest level first, so a placeholder pairs with the hub entry
            // it most plausibly duplicates.
            own.iter()
                .enumerate()
                .filter(|(_, d)| {
                    is_generic_name(&d.name)
                        && d.brand == device.brand
                        && same_link_class(d.link, device.link)
                })
                .filter_map(|(at, d)| match (d.percent, device.percent) {
                    (Some(a), Some(b)) if a.abs_diff(b) <= GENERIC_PAIR_PERCENT_TOLERANCE => {
                        Some((at, a.abs_diff(b)))
                    }
                    _ => None,
                })
                .min_by_key(|&(_, diff)| diff)
                .map(|(at, _)| at)
        });
        if let Some(at) = paired {
            own.remove(at);
        }
        own.push(device);
    }
    own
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
            let buds = s.buds.map(|b| {
                BudsLevel::from_raw(b.left, b.right, b.left_charging, b.right_charging, b.case)
            });
            let name = hub_display_name(&s.name, &s.detail, &s.level_text, s.percent, buds.as_ref());
            let kind = match s.kind {
                DeviceKind::Mouse => crate::DeviceKind::Mouse,
                DeviceKind::Keyboard => crate::DeviceKind::Keyboard,
                DeviceKind::Earbuds => crate::DeviceKind::Earbuds,
                DeviceKind::Headset => crate::DeviceKind::Headset,
                DeviceKind::Gamepad => crate::DeviceKind::Gamepad,
                DeviceKind::Speaker => crate::DeviceKind::Speaker,
                _ => infer_kind(&name, buds.as_ref()),
            };
            DeviceBattery {
                name,
                kind,
                brand,
                link,
                percent: hub_percent(s.percent, buds.as_ref()),
                charging: Some(s.charging || s.full),
                buds,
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
            kind: DeviceKind::Mouse,
            brand: Brand::Logitech,
            link: Link::Receiver(None),
            percent,
            charging,
            buds: None,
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

#[cfg(test)]
mod buds_tests {
    use super::*;

    #[test]
    fn both_buds_and_case_map_through() {
        let buds = BudsLevel::from_raw(80, 75, false, true, Some((40, true)));
        assert_eq!(
            buds,
            BudsLevel {
                left: Some(80),
                right: Some(75),
                left_charging: false,
                right_charging: true,
                case: Some(40),
                case_charging: true,
            }
        );
        assert_eq!(buds.weaker(), Some(75));
        assert!(buds.has_levels());
        assert_eq!(
            buds.summary("Left", "Right", "Case").as_deref(),
            Some("Left 80% · Right 75%⚡ · Case 40%⚡")
        );
    }

    #[test]
    fn one_bud_offline_shows_a_placeholder() {
        // -1 is the drivers' "not reported" (in the case or off).
        let buds = BudsLevel::from_raw(-1, 70, false, false, None);
        assert_eq!(buds.left, None);
        assert_eq!(buds.right, Some(70));
        assert_eq!(buds.case, None);
        assert_eq!(buds.weaker(), Some(70), "the reported bud is the headline level");
        assert_eq!(buds.summary("L", "R", "Case").as_deref(), Some("L — · R 70%"));
    }

    #[test]
    fn case_only_and_empty_readings() {
        // Neither bud out, but the case reported: still worth showing.
        let buds = BudsLevel::from_raw(-1, -1, false, false, Some((55, false)));
        assert_eq!(buds.weaker(), None);
        assert!(buds.has_levels());
        assert_eq!(buds.summary("L", "R", "Case").as_deref(), Some("L — · R — · Case 55%"));
        // Nothing at all: no summary line.
        let buds = BudsLevel::from_raw(-1, -1, false, false, None);
        assert!(!buds.has_levels());
        assert_eq!(buds.summary("L", "R", "Case"), None);
    }

    #[test]
    fn out_of_range_levels_are_not_reported() {
        let buds = BudsLevel::from_raw(127, -5, false, false, Some((101, true)));
        assert_eq!(buds.left, None);
        assert_eq!(buds.right, None);
        assert_eq!(buds.case, None);
        assert_eq!(BudsLevel::from_raw(0, 100, false, false, None).weaker(), Some(0));
    }

    #[test]
    fn buds_devices_do_not_repeat_the_detail_in_the_name() {
        let buds = BudsLevel::from_raw(80, 75, false, false, Some((40, false)));
        assert_eq!(
            hub_display_name("Buds Pro", "L 80%, R 75%, case 40%", "", 75, Some(&buds)),
            "Buds Pro",
            "per-bud levels are shown on the card and tooltip, not in the name"
        );
        // No per-bud levels: the detail fold-in stays, so nothing is lost
        // (drivers that only write a detail breakdown keep showing it).
        assert_eq!(
            hub_display_name("Buds Pro", "L 80%, R 75%", "", 75, None),
            "Buds Pro (L 80%, R 75%)"
        );
        let empty = BudsLevel::from_raw(-1, -1, false, false, None);
        assert_eq!(
            hub_display_name("Buds Pro", "L –, R –", "", -1, Some(&empty)),
            "Buds Pro (L –, R –)",
            "an all-unreported buds reading does not suppress the detail"
        );
        // The coarse level text fallback is unchanged.
        assert_eq!(hub_display_name("Mouse", "", "Low", -1, None), "Mouse (Low)");
        assert_eq!(hub_display_name("Mouse", "", "Low", 42, None), "Mouse");
        assert_eq!(hub_display_name("Mouse", "", "", 42, None), "Mouse");
    }

    #[test]
    fn headline_percent_is_the_weaker_bud() {
        let buds = BudsLevel::from_raw(80, 15, false, false, Some((90, false)));
        assert_eq!(hub_percent(80, Some(&buds)), Some(15), "the lower bud wins over the driver level");
        let one = BudsLevel::from_raw(-1, 33, false, false, None);
        assert_eq!(hub_percent(-1, Some(&one)), Some(33));
        // Neither bud reported: the driver's level stands (case fallback).
        let case_only = BudsLevel::from_raw(-1, -1, false, false, Some((55, false)));
        assert_eq!(hub_percent(55, Some(&case_only)), Some(55));
        // No buds at all: the driver's level, range-checked as before.
        assert_eq!(hub_percent(42, None), Some(42));
        assert_eq!(hub_percent(-1, None), None);
        assert_eq!(hub_percent(101, None), None);
    }

    #[test]
    fn low_battery_judges_earbuds_by_the_weaker_bud() {
        // The watcher reads the headline percent, which the mapping sets to
        // the weaker bud: L 15% / R 90% reminds, L 90% / R 85% does not.
        let earbuds = |left: i32, right: i32| {
            let buds = BudsLevel::from_raw(left, right, false, false, None);
            DeviceBattery {
                name: "Buds Pro".to_string(),
                kind: DeviceKind::Earbuds,
                brand: Brand::Bluetooth,
                link: Link::Bluetooth,
                percent: hub_percent(-1, Some(&buds)),
                charging: Some(false),
                buds: Some(buds),
                product_id: None,
                updated: SystemTime::now(),
            }
        };
        let mut w = LowBatteryWatcher::new();
        assert!(w.check(&[earbuds(90, 85)]).is_empty());
        assert_eq!(
            w.check(&[earbuds(15, 90)]),
            vec![LowBatteryAlert { name: "Buds Pro".into(), percent: 15 }]
        );
    }
    #[test]
    fn kind_is_inferred_from_model_names() {
        assert_eq!(infer_kind("MX Master 3S", None), DeviceKind::Mouse);
        assert_eq!(infer_kind("Razer Viper V3 Pro", None), DeviceKind::Mouse);
        assert_eq!(infer_kind("MX Keys S", None), DeviceKind::Keyboard);
        assert_eq!(infer_kind("Razer BlackWidow V4", None), DeviceKind::Keyboard);
        assert_eq!(infer_kind("Galaxy Buds3 Pro", None), DeviceKind::Earbuds);
        assert_eq!(infer_kind("Razer Kraken V3 Pro", None), DeviceKind::Headset);
        assert_eq!(infer_kind("Xbox Wireless Controller", None), DeviceKind::Gamepad);
        assert_eq!(infer_kind("Logitech device (receiver slot 2)", None), DeviceKind::Other);
        let buds = BudsLevel::from_raw(80, 75, false, false, None);
        assert_eq!(infer_kind("Mystery", Some(&buds)), DeviceKind::Earbuds);
    }
}


#[cfg(test)]
mod merge_tests {
    use super::*;

    fn entry(name: &str, brand: Brand, link: Link, percent: u8, product_id: Option<u16>) -> DeviceBattery {
        DeviceBattery {
            name: name.to_string(),
            kind: DeviceKind::Other,
            brand,
            link,
            percent: Some(percent),
            charging: Some(false),
            buds: None,
            product_id,
            updated: SystemTime::now(),
        }
    }

    fn names(devices: &[DeviceBattery]) -> Vec<&str> {
        devices.iter().map(|d| d.name.as_str()).collect()
    }

    #[test]
    fn receiver_slot_placeholder_pairs_with_the_named_hub_entry() {
        // The reported duplicate: one mouse, our placeholder slot entry and
        // the hub chain's named entry, same level, different product ids
        // (ours is the receiver's, the hub's is the mouse's).
        let own = vec![entry(
            "Logitech device (receiver slot 1)",
            Brand::Logitech,
            Link::Receiver(Some(1)),
            75,
            Some(0xC54D),
        )];
        let hub = vec![entry(
            "Logitech G PRO X SUPERLIGHT 2",
            Brand::Logitech,
            Link::Receiver(None),
            75,
            Some(0x40B9),
        )];
        assert_eq!(names(&merge_hub_devices(own, hub)), ["Logitech G PRO X SUPERLIGHT 2"]);
    }

    #[test]
    fn hard_matches_drop_ours_and_keep_the_hub_reading() {
        // Same product id, different names: ours goes (this used to survive,
        // because removal only compared names).
        let own = vec![entry("Razer device (PID 00AB)", Brand::Razer, Link::Receiver(None), 60, Some(0x00AB))];
        let hub = vec![entry("Razer Viper V3 Pro", Brand::Razer, Link::Receiver(None), 61, Some(0x00AB))];
        let merged = merge_hub_devices(own, hub);
        assert_eq!(names(&merged), ["Razer Viper V3 Pro"]);
        assert_eq!(merged[0].percent, Some(61), "the hub reading wins");

        // Same base name under a folded-in detail suffix.
        let own = vec![entry("Galaxy Buds3 Pro", Brand::Bluetooth, Link::Bluetooth, 70, None)];
        let hub = vec![entry("Galaxy Buds3 Pro (L 70%, R 72%)", Brand::Bluetooth, Link::Bluetooth, 70, None)];
        assert_eq!(merge_hub_devices(own, hub).len(), 1);
    }

    #[test]
    fn two_real_devices_are_not_collapsed() {
        // Mouse and keyboard on one receiver; the hub chain only found the
        // mouse. The keyboard's placeholder entry must survive.
        let own = vec![
            entry("Logitech device (receiver slot 1)", Brand::Logitech, Link::Receiver(Some(1)), 75, Some(0xC54D)),
            entry("Logitech device (receiver slot 2)", Brand::Logitech, Link::Receiver(Some(2)), 60, Some(0xC54D)),
        ];
        let hub = vec![entry(
            "Logitech G PRO X SUPERLIGHT 2",
            Brand::Logitech,
            Link::Receiver(None),
            75,
            Some(0x40B9),
        )];
        let merged = merge_hub_devices(own, hub);
        assert_eq!(merged.len(), 2);
        assert!(names(&merged).contains(&"Logitech device (receiver slot 2)"));

        // Both found by the hub chain: both placeholders pair off, two stay.
        let own = vec![
            entry("Logitech device (receiver slot 1)", Brand::Logitech, Link::Receiver(Some(1)), 75, Some(0xC54D)),
            entry("Logitech device (receiver slot 2)", Brand::Logitech, Link::Receiver(Some(2)), 60, Some(0xC54D)),
        ];
        let hub = vec![
            entry("Logitech G PRO X SUPERLIGHT 2", Brand::Logitech, Link::Receiver(None), 74, Some(0x40B9)),
            entry("Logitech MX Keys S", Brand::Logitech, Link::Receiver(None), 60, Some(0xB369)),
        ];
        assert_eq!(merge_hub_devices(own, hub).len(), 2);
    }

    #[test]
    fn placeholder_without_a_hub_counterpart_stays() {
        // Only our reader found it: shown unnamed rather than hidden.
        let own = vec![entry(
            "Logitech device (receiver slot 1)",
            Brand::Logitech,
            Link::Receiver(Some(1)),
            75,
            Some(0xC54D),
        )];
        assert_eq!(merge_hub_devices(own, Vec::new()).len(), 1);

        // A same-brand hub entry at a far-off level is a different device.
        let own = vec![entry(
            "Logitech device (receiver slot 1)",
            Brand::Logitech,
            Link::Receiver(Some(1)),
            75,
            Some(0xC54D),
        )];
        let hub = vec![entry("Logitech MX Keys S", Brand::Logitech, Link::Receiver(None), 40, Some(0xB369))];
        assert_eq!(merge_hub_devices(own, hub).len(), 2);

        // Different brand or different link class never pairs.
        let own = vec![entry(
            "Logitech device (receiver slot 1)",
            Brand::Logitech,
            Link::Receiver(Some(1)),
            75,
            Some(0xC54D),
        )];
        let hub = vec![entry("Razer Viper V3 Pro", Brand::Razer, Link::Receiver(None), 75, Some(0x00AB))];
        assert_eq!(merge_hub_devices(own, hub).len(), 2);
        let own = vec![entry(
            "Logitech device (receiver slot 1)",
            Brand::Logitech,
            Link::Receiver(Some(1)),
            75,
            Some(0xC54D),
        )];
        let hub = vec![entry("Logitech MX Master 3S", Brand::Logitech, Link::Bluetooth, 75, Some(0xB034))];
        assert_eq!(merge_hub_devices(own, hub).len(), 2);
    }

    #[test]
    fn placeholder_and_base_name_recognition() {
        assert!(is_generic_name("Logitech device (receiver slot 3)"));
        assert!(is_generic_name("Logitech device"));
        assert!(is_generic_name("Razer device (PID 00AB)"));
        assert!(is_generic_name("HID device (046D:C54D)"));
        assert!(!is_generic_name("Logitech G PRO X SUPERLIGHT 2"));
        assert_eq!(base_name("Buds Pro (L 80%, R 75%)"), "Buds Pro");
        assert_eq!(base_name("MX Master 3S"), "MX Master 3S");
    }
}
