//! Logitech HID++ 2.0 battery reading, from the public feature documentation.
//!
//! Reports: short `0x10` (7 bytes) and long `0x11` (20 bytes), laid out as
//! `[report_id, device_index, feature_index, function<<4 | software_id, params…]`.
//! Behind a receiver the device index is the slot (1–6); a directly paired Bluetooth
//! device answers as `0xFF`. Feature index 0 is always Root; `getFeature` (function 0)
//! maps a feature id to the index the device assigned it.
//!
//! Battery features: `0x1004` Unified Battery (preferred) and `0x1000` Battery Status.

pub const VENDOR_ID: u16 = 0x046D;
pub const REPORT_SHORT: u8 = 0x10;
pub const REPORT_LONG: u8 = 0x11;
pub const SHORT_LEN: usize = 7;
pub const LONG_LEN: usize = 20;
/// Our software id in requests, so replies to us can be told from notifications (id 0).
pub const SOFTWARE_ID: u8 = 0x0B;

pub const FEATURE_ROOT: u16 = 0x0000;
pub const FEATURE_BATTERY_STATUS: u16 = 0x1000;
pub const FEATURE_UNIFIED_BATTERY: u16 = 0x1004;

/// Receiver product ids (Unifying, Bolt, LIGHTSPEED families) — behind these, slots 1–6
/// are probed. Anything else from Logitech is treated as a direct (Bluetooth/wired) device.
pub const RECEIVER_PIDS: &[u16] = &[
    0xC52B, // Unifying
    0xC532, // Unifying (alt)
    0xC534, // Unifying (alt)
    0xC548, // Bolt
    0xC539, // LIGHTSPEED (G603/G604 era)
    0xC53A, // LIGHTSPEED
    0xC53F, // LIGHTSPEED
    0xC547, // LIGHTSPEED (PRO X Superlight era)
    0xC54D, // LIGHTSPEED (G502 X era)
    0xC54F, // LIGHTSPEED
    0xC55B, // LIGHTSPEED (newer)
];

pub fn is_receiver(product_id: u16) -> bool {
    RECEIVER_PIDS.contains(&product_id)
}

/// A parsed battery answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub percent: u8,
    pub charging: bool,
}

/// Builds a short-report request. `params` is truncated/padded to the 3 bytes a short
/// report carries.
pub fn short_request(device_index: u8, feature_index: u8, function: u8, params: &[u8]) -> [u8; SHORT_LEN] {
    let mut r = [0u8; SHORT_LEN];
    r[0] = REPORT_SHORT;
    r[1] = device_index;
    r[2] = feature_index;
    r[3] = (function << 4) | SOFTWARE_ID;
    for (dst, src) in r[4..].iter_mut().zip(params) {
        *dst = *src;
    }
    r
}

/// Root `getFeature(feature_id)`: the answer's first param byte is the feature index
/// (0 when the device does not have the feature).
pub fn get_feature_request(device_index: u8, feature_id: u16) -> [u8; SHORT_LEN] {
    short_request(device_index, 0, 0, &feature_id.to_be_bytes())
}

/// Whether `report` is the reply to a request we sent to `device_index`/`feature_index`
/// with `function`, rather than a notification or another slot's traffic. HID++ errors
/// come back with feature index `0xFF` (2.0) or the function byte `0x8F` (1.0 style);
/// both are recognised by [`is_error`], not here.
pub fn is_reply(report: &[u8], device_index: u8, feature_index: u8, function: u8) -> bool {
    report.len() >= 4
        && (report[0] == REPORT_SHORT || report[0] == REPORT_LONG)
        && report[1] == device_index
        && report[2] == feature_index
        && report[3] >> 4 == function
        && report[3] & 0x0F == SOFTWARE_ID
}

pub fn is_error(report: &[u8], device_index: u8) -> bool {
    report.len() >= 4
        && (report[0] == REPORT_SHORT || report[0] == REPORT_LONG)
        && report[1] == device_index
        && (report[2] == 0xFF || report[3] == 0x8F)
}

/// Parses a Root `getFeature` reply into the feature index, `None` if absent/error.
pub fn parse_feature_index(report: &[u8], device_index: u8) -> Option<u8> {
    if is_error(report, device_index) || !is_reply(report, device_index, 0, 0) {
        return None;
    }
    match report[4] {
        0 => None,
        index => Some(index),
    }
}

/// `0x1004` Unified Battery, function 1 `getStatus`:
/// params = `[level %, level flags, charging status, …]` where charging status
/// 0 = discharging, 1 = charging, 2 = slow charging, 3 = complete, 4 = error.
pub fn parse_unified_battery(report: &[u8], device_index: u8, feature_index: u8) -> Option<Reading> {
    if !is_reply(report, device_index, feature_index, 1) || report.len() < 7 {
        return None;
    }
    let percent = report[4].min(100);
    let charging = matches!(report[6], 1 | 2 | 3);
    Some(Reading { percent, charging })
}

/// `0x1000` Battery Status, function 0 `getBatteryLevelStatus`:
/// params = `[level %, next level %, status]` where status 0 = discharging,
/// 1 = charging, 2 = charge complete (higher values are error states).
pub fn parse_battery_status(report: &[u8], device_index: u8, feature_index: u8) -> Option<Reading> {
    if !is_reply(report, device_index, feature_index, 0) || report.len() < 7 {
        return None;
    }
    let percent = report[4].min(100);
    let charging = matches!(report[6], 1 | 2);
    Some(Reading { percent, charging })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_layout() {
        let r = get_feature_request(2, FEATURE_UNIFIED_BATTERY);
        assert_eq!(r, [0x10, 2, 0, SOFTWARE_ID, 0x10, 0x04, 0]);
    }

    #[test]
    fn feature_discovery() {
        let reply = [0x10, 1, 0, SOFTWARE_ID, 9, 0, 1];
        assert_eq!(parse_feature_index(&reply, 1), Some(9));
        let absent = [0x10, 1, 0, SOFTWARE_ID, 0, 0, 0];
        assert_eq!(parse_feature_index(&absent, 1), None);
        let error = [0x10, 1, 0xFF, SOFTWARE_ID, 0x10, 0x04, 0x08];
        assert_eq!(parse_feature_index(&error, 1), None);
        // Another slot's reply is not ours.
        assert_eq!(parse_feature_index(&reply, 2), None);
    }

    #[test]
    fn unified_battery() {
        let reply = [0x11, 0xFF, 9, (1 << 4) | SOFTWARE_ID, 73, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_unified_battery(&reply, 0xFF, 9), Some(Reading { percent: 73, charging: true }));
        let mut discharging = reply;
        discharging[6] = 0;
        assert_eq!(parse_unified_battery(&discharging, 0xFF, 9).map(|r| r.charging), Some(false));
    }

    #[test]
    fn battery_status() {
        let reply = [0x10, 3, 5, SOFTWARE_ID, 41, 40, 0];
        assert_eq!(parse_battery_status(&reply, 3, 5), Some(Reading { percent: 41, charging: false }));
        let full = [0x10, 3, 5, SOFTWARE_ID, 100, 100, 2];
        assert_eq!(parse_battery_status(&full, 3, 5).map(|r| r.charging), Some(true));
    }

    #[test]
    fn notifications_are_not_replies() {
        // Software id 0: a notification, even with matching feature/function.
        let note = [0x10, 1, 9, 1 << 4, 50, 0, 0];
        assert!(!is_reply(&note, 1, 9, 1));
    }
}
