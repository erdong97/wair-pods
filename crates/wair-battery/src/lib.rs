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
mod bluetooth;
#[cfg(windows)]
mod hid;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Who made the device, as far as the reader that found it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Brand {
    Logitech,
    Razer,
    Bluetooth,
}

impl Brand {
    pub fn label(self) -> &'static str {
        match self {
            Brand::Logitech => "Logitech",
            Brand::Razer => "Razer",
            Brand::Bluetooth => "Bluetooth",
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

/// One pass over every reader. Devices that do not answer are simply absent; a reader that
/// fails outright logs and contributes nothing, so the list is best-effort by design.
pub fn scan() -> Vec<DeviceBattery> {
    #[cfg(windows)]
    {
        let mut out = hid::scan_hid();
        out.extend(bluetooth::scan_bluetooth(&out));
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The latest scan, refreshed on a background thread.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub devices: Vec<DeviceBattery>,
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
                let devices = scan();
                {
                    let mut s = snap.lock().unwrap_or_else(|e| e.into_inner());
                    s.devices = devices;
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
