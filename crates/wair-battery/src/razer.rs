//! Razer's 90-byte HID report protocol, as documented by the open-source community
//! (OpenRazer and friends). One report, sent and answered as a HID feature report:
//!
//! ```text
//! [0]     status            0 = new request, 2 = success, 3 = failure, 4 = timeout,
//!                           5 = not supported
//! [1]     transaction id    device family dependent (0xFF on newer gear, 0x1F/0x3F older)
//! [2..4]  remaining packets (big-endian, 0 for our single-packet queries)
//! [4]     protocol type     0
//! [5]     data size         bytes of args the command uses
//! [6]     command class
//! [7]     command id        bit 7 set = "get" variant
//! [8..88] args              80 bytes; battery answers land in args[1]
//! [88]    crc               XOR of bytes 2..88
//! [89]    reserved          0
//! ```
//!
//! Battery: class `0x07`, id `0x80` get level (args[1] = 0–255), id `0x84` get charging
//! state (args[1] = 1 while charging). The same class/id pair covers mice, keyboards and
//! headsets; only the transaction id and which HID interface answers vary by model.

pub const VENDOR_ID: u16 = 0x1532;
pub const REPORT_LEN: usize = 90;

pub const STATUS_NEW: u8 = 0x00;
pub const STATUS_SUCCESS: u8 = 0x02;

pub const CLASS_BATTERY: u8 = 0x07;
pub const CMD_GET_BATTERY_LEVEL: u8 = 0x80;
pub const CMD_GET_CHARGING_STATE: u8 = 0x84;

/// Transaction ids to try, most common first. A wrong one usually answers "not supported"
/// or stays silent, so trying the next is safe.
pub const TRANSACTION_IDS: &[u8] = &[0xFF, 0x1F, 0x3F, 0x9F];

/// Known wireless models: (product id, name, preferred transaction id). The table only
/// names the device and orders the transaction-id attempts — unknown product ids are
/// still queried generically. PIDs are the wireless (receiver) ids where they differ
/// from the wired ones; a wired/charging connection may present a sibling id.
pub const KNOWN_MODELS: &[(u16, &str, u8)] = &[
    // Mice
    (0x007A, "Razer Viper Ultimate", 0x3F),
    (0x007B, "Razer Viper Ultimate (dock)", 0x3F),
    (0x007C, "Razer DeathAdder V2 Pro", 0x3F),
    (0x0088, "Razer Basilisk Ultimate", 0x3F),
    (0x008F, "Razer Naga Pro", 0x3F),
    (0x0094, "Razer Orochi V2", 0x1F),
    (0x00A5, "Razer Viper V2 Pro", 0x1F),
    (0x00AA, "Razer Basilisk V3 Pro", 0x1F),
    (0x00B6, "Razer DeathAdder V3 Pro", 0x1F),
    (0x00B7, "Razer DeathAdder V3 Pro (wired)", 0x1F),
    (0x00C0, "Razer Viper V3 Pro", 0xFF),
    (0x00C4, "Razer DeathAdder V3 HyperSpeed", 0xFF),
    (0x00D6, "Razer Basilisk V3 Pro 35K", 0xFF),
    (0x00D9, "Razer Viper V3 HyperSpeed", 0xFF),
    (0x0099, "Razer Pro Click", 0x1F),
    (0x00A0, "Razer Pro Click Mini", 0x1F),
    // Keyboards
    (0x025A, "Razer BlackWidow V3 Pro", 0x1F),
    (0x0290, "Razer DeathStalker V2 Pro", 0x1F),
    (0x0292, "Razer DeathStalker V2 Pro TKL", 0x1F),
    (0x02A6, "Razer BlackWidow V4 Pro", 0xFF),
    // Headsets
    (0x0528, "Razer Kraken V3 Pro", 0x1F),
    (0x052E, "Razer BlackShark V2 Pro", 0x1F),
    (0x0552, "Razer Barracuda X", 0x1F),
    (0x0554, "Razer Barracuda Pro", 0xFF),
];

pub fn known_model(product_id: u16) -> Option<(&'static str, u8)> {
    KNOWN_MODELS.iter().find(|(pid, _, _)| *pid == product_id).map(|(_, name, tid)| (*name, *tid))
}

/// Builds a request report. `args` is copied into the 80-byte args field.
pub fn request(transaction_id: u8, command_class: u8, command_id: u8, args: &[u8]) -> [u8; REPORT_LEN] {
    let mut r = [0u8; REPORT_LEN];
    r[0] = STATUS_NEW;
    r[1] = transaction_id;
    r[5] = args.len().min(80) as u8;
    r[6] = command_class;
    r[7] = command_id;
    r[8..8 + args.len().min(80)].copy_from_slice(&args[..args.len().min(80)]);
    r[88] = crc(&r);
    r
}

/// XOR of bytes 2..88, the report's checksum byte.
pub fn crc(report: &[u8; REPORT_LEN]) -> u8 {
    report[2..88].iter().fold(0u8, |acc, b| acc ^ b)
}

/// A parsed battery answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub percent: u8,
    pub charging: Option<bool>,
}

/// Whether `report` is a successful answer to the given command. Some firmware echoes
/// the command id with bit 7 clear, so both forms count.
pub fn is_success(report: &[u8], command_class: u8, command_id: u8) -> bool {
    report.len() >= REPORT_LEN
        && report[0] == STATUS_SUCCESS
        && report[6] == command_class
        && (report[7] == command_id || report[7] == command_id & 0x7F)
}

/// Parses a get-battery-level answer: args[1] is 0–255.
pub fn parse_battery_level(report: &[u8]) -> Option<u8> {
    if !is_success(report, CLASS_BATTERY, CMD_GET_BATTERY_LEVEL) {
        return None;
    }
    let raw = report[9] as u32;
    Some(((raw * 100 + 127) / 255) as u8)
}

/// Parses a get-charging-state answer: args[1] is 1 while charging.
pub fn parse_charging(report: &[u8]) -> Option<bool> {
    if !is_success(report, CLASS_BATTERY, CMD_GET_CHARGING_STATE) {
        return None;
    }
    Some(report[9] != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(command_id: u8, value: u8) -> [u8; REPORT_LEN] {
        let mut r = request(0xFF, CLASS_BATTERY, command_id, &[0, value]);
        r[0] = STATUS_SUCCESS;
        r[88] = crc(&r);
        r
    }

    #[test]
    fn request_layout_and_crc() {
        let r = request(0x1F, CLASS_BATTERY, CMD_GET_BATTERY_LEVEL, &[0, 0]);
        assert_eq!(&r[..8], &[0, 0x1F, 0, 0, 0, 2, 0x07, 0x80]);
        assert_eq!(r[88], crc(&r));
        assert_eq!(r[89], 0);
    }

    #[test]
    fn battery_level_scales() {
        assert_eq!(parse_battery_level(&answer(CMD_GET_BATTERY_LEVEL, 255)), Some(100));
        assert_eq!(parse_battery_level(&answer(CMD_GET_BATTERY_LEVEL, 0)), Some(0));
        assert_eq!(parse_battery_level(&answer(CMD_GET_BATTERY_LEVEL, 128)), Some(50));
    }

    #[test]
    fn charging_state() {
        assert_eq!(parse_charging(&answer(CMD_GET_CHARGING_STATE, 1)), Some(true));
        assert_eq!(parse_charging(&answer(CMD_GET_CHARGING_STATE, 0)), Some(false));
    }

    #[test]
    fn failures_are_not_readings() {
        let mut r = answer(CMD_GET_BATTERY_LEVEL, 200);
        r[0] = 0x03; // failure
        assert_eq!(parse_battery_level(&r), None);
        let mut wrong = answer(CMD_GET_CHARGING_STATE, 200);
        wrong[0] = STATUS_SUCCESS;
        assert_eq!(parse_battery_level(&wrong), None);
    }

    #[test]
    fn known_models() {
        assert_eq!(known_model(0x00B6).map(|(n, _)| n), Some("Razer DeathAdder V3 Pro"));
        assert_eq!(known_model(0xFFFF), None);
    }
}
