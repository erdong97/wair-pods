//! Vendored BatteryHub driver layer.
//!
//! Source: https://github.com/ferloom/Wireless-Device-Battery-Monitor
//! (commit 4054cd0da89f5bfe2de7bd0b89ea8467e34014cd, 2026-12-29), GPL-3.0-or-later,
//! itself a Rust recode of krisgfx9's C++ BatteryHub (GPL-3.0). The driver chain
//! (`drivers/`), the device model (`device`), the Win32 HID layer (`hid`), the BLE
//! watcher (`ble`), `util` and the registry helpers in `install` are copied as-is
//! except for `crate::` paths, which now point at `crate::batteryhub::`.
//!
//! The taskbar UI and everything only it needed were not copied. The small modules
//! below (`history`, `i18n`, `report`, `audio`, `dashboard`, `quiet`, `update`) are
//! minimal stand-ins for the handful of helpers the drivers call: timestamps, identity
//! translation (driver strings stay English; the page around them is localized),
//! name cleaning, "is audio playing" (answered `false`, so drivers always query),
//! local-time conversion for one log parser, and a SHA-256 hex helper.
//!
//! See THIRD-PARTY-NOTICES.md at the repository root for the full notices.

pub mod ble;
pub mod device;
pub mod drivers;
pub mod hid;
pub mod install;
pub mod util;

pub mod history {
    /// Unix seconds now (the only piece of BatteryHub's history module drivers use).
    pub fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

pub mod i18n {
    /// Marks a string for translation upstream; here it passes through unchanged.
    pub const fn n_(s: &'static str) -> &'static str {
        s
    }

    /// Identity translation: vendored driver strings stay English.
    pub fn tr(s: &str) -> String {
        s.to_string()
    }

    /// `{name}` substitution without translation.
    pub fn trf(template: &str, args: &[(&str, &str)]) -> String {
        let mut out = template.to_string();
        for (name, value) in args {
            out = out.replace(&format!("{{{name}}}"), value);
        }
        out
    }
}

pub mod report {
    /// Copied from BatteryHub's report module: strips control characters and
    /// rejects names with nothing alphanumeric in them.
    pub fn clean_name(s: &str) -> String {
        let t: String = s.chars().filter(|c| !c.is_control()).collect();
        let t = t.trim();
        if t.chars().any(|c| c.is_alphanumeric()) { t.to_string() } else { String::new() }
    }
}

pub mod audio {
    /// Upstream checks whether an audio endpoint is playing before querying some
    /// headsets. Answering `false` ("not silent") makes those drivers query as
    /// usual; the check only ever skipped a query to avoid disturbing playback.
    pub fn silent(_name_part: &str) -> bool {
        false
    }
}

pub mod dashboard {
    use super::device::DeviceStatus;

    /// Broken-down local time (fields as `SYSTEMTIME` reports them).
    pub struct Local {
        pub year: u16,
        pub month: u16,
        pub day: u16,
        pub hour: u16,
        pub minute: u16,
        pub second: u16,
        pub weekday: u16,
    }

    /// Unix seconds -> local broken-down time (for the Turtle Beach log parser).
    pub fn local(t: u64) -> Local {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        let ft_val = (t + 11_644_473_600) * 10_000_000;
        let ft = FILETIME { dwLowDateTime: ft_val as u32, dwHighDateTime: (ft_val >> 32) as u32 };
        let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
        // SAFETY: both SYSTEMTIME out-params are valid; failure leaves `loc` as UTC.
        unsafe {
            let ok = FileTimeToSystemTime(&ft, &mut utc).is_ok()
                && SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).is_ok();
            if !ok {
                loc = utc;
            }
        }
        Local {
            year: loc.wYear,
            month: loc.wMonth,
            day: loc.wDay,
            hour: loc.wHour,
            minute: loc.wMinute,
            second: loc.wSecond,
            weekday: loc.wDayOfWeek,
        }
    }

    /// Only used by a vendored unit test that round-trips a status line; the real
    /// dashboard encoding is part of the taskbar UI that was not copied.
    pub fn encode_live_status(s: &DeviceStatus, name: &str) -> String {
        format!("{}\t{}\t{}", name, s.percent, s.charging as u8)
    }

    /// Counterpart of the stub above, for the same vendored test.
    pub fn decode_status(line: &str) -> Option<(DeviceStatus, String)> {
        let mut parts = line.split('\t');
        let name = parts.next()?.to_string();
        let mut s = DeviceStatus::default();
        s.name = name.clone();
        s.percent = parts.next()?.parse().ok()?;
        s.charging = parts.next()? == "1";
        Some((s, name))
    }
}

pub mod quiet {
    /// Upstream watches user input to pause polling while the PC is unattended;
    /// only mentioned in a comment in the vendored code.
    pub struct InputWatch;
}

pub mod update {
    /// SHA-256 of `data` as lowercase hex (used by install.rs to verify a file).
    pub fn sha256_hex(data: &[u8]) -> Result<String, String> {
        use windows::Win32::Security::Cryptography::{
            BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,
            BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash,
            BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
        };
        // SAFETY: standard BCrypt sequence; every handle is closed on all paths.
        unsafe {
            let mut alg = BCRYPT_ALG_HANDLE::default();
            BCryptOpenAlgorithmProvider(
                &mut alg,
                BCRYPT_SHA256_ALGORITHM,
                None,
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
            ;
            if alg.0.is_null() {
                return Err("BCryptOpenAlgorithmProvider failed".to_string());
            }
            let mut hash = BCRYPT_HASH_HANDLE::default();
            let mut out = [0u8; 32];
            let mut status = BCryptCreateHash(alg, &mut hash, None, None, 0);
            if status.0 >= 0 {
                status = BCryptHashData(hash, data, 0);
            }
            if status.0 >= 0 {
                status = BCryptFinishHash(hash, &mut out, 0);
            }
            if !hash.0.is_null() {
                let _ = BCryptDestroyHash(hash);
            }
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
            if status.0 >= 0 {
                Ok(out.iter().map(|b| format!("{b:02x}")).collect())
            } else {
                Err(format!("BCrypt failed: {:#x}", status.0))
            }
        }
    }
}
