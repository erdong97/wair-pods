//! Fallback: paired Bluetooth devices Windows itself knows a battery level for.
//!
//! Windows exposes the level as a device property (`DEVPKEY_Bluetooth_BatteryLevel`,
//! a byte) on the Bluetooth device node — the same value Settings shows. It is only
//! present for devices that reported one, so this is strictly best-effort: anything
//! missing or unreadable is skipped, never an error. AirPods are left out (the main
//! window already shows them) and so is anything the HID readers already found.

use std::ptr;
use std::time::SystemTime;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_PRESENT, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDevicePropertyW,
};
use windows_sys::Win32::Devices::Properties::DEVPKEY_Device_FriendlyName;
use windows_sys::Win32::Foundation::{DEVPROPKEY, INVALID_HANDLE_VALUE};
use windows_sys::core::GUID;

use crate::{Access, Brand, DeviceBattery, InterfaceDiag, Link, base_name};

/// Bluetooth device setup class.
const GUID_BLUETOOTH_CLASS: GUID = GUID::from_u128(0xE0CBF06C_CD8B_4647_BB8A_263B43F0F974);
/// Battery level percent, as a byte. (Documented in community references for the
/// Bluetooth battery property; absent on most device nodes.)
const DEVPKEY_BLUETOOTH_BATTERY_LEVEL: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
    pid: 2,
};
const DEVPROP_TYPE_BYTE: u32 = 0x0000_0003;
const DEVPROP_TYPE_STRING: u32 = 0x0000_0012;

fn property(list: isize, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<(u32, Vec<u8>)> {
    let mut ty: u32 = 0;
    let mut required: u32 = 0;
    // SAFETY: list is open, data/key outlive the call; null buffer probes the size.
    unsafe {
        SetupDiGetDevicePropertyW(list, data, key, &mut ty, ptr::null_mut(), 0, &mut required, 0);
    }
    if required == 0 || required > 4096 {
        return None;
    }
    let mut buf = vec![0u8; required as usize];
    // SAFETY: buf holds `required` bytes.
    let ok = unsafe {
        SetupDiGetDevicePropertyW(list, data, key, &mut ty, buf.as_mut_ptr(), required, &mut required, 0)
    };
    if ok == 0 {
        return None;
    }
    buf.truncate(required as usize);
    Some((ty, buf))
}

pub fn scan_bluetooth(already: &[DeviceBattery]) -> (Vec<DeviceBattery>, InterfaceDiag) {
    let mut diag = InterfaceDiag {
        product: "蓝牙兜底（Windows 已知电量）".to_string(),
        access: Access::ZeroAccess,
        ..Default::default()
    };
    let mut seen_nodes = 0usize;
    let mut with_level = 0usize;
    // SAFETY: the class GUID outlives the call; the list is destroyed below.
    let list = unsafe { SetupDiGetClassDevsW(&GUID_BLUETOOTH_CLASS, ptr::null(), ptr::null_mut(), DIGCF_PRESENT) };
    if list == INVALID_HANDLE_VALUE as isize {
        diag.notes.push("枚举蓝牙设备失败".to_string());
        return (Vec::new(), diag);
    }
    let mut out = Vec::new();
    for index in 0..256u32 {
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: list is open, data is sized.
        if unsafe { SetupDiEnumDeviceInfo(list, index, &mut data) } == 0 {
            break;
        }
        seen_nodes += 1;
        let Some((ty, buf)) = property(list, &data, &DEVPKEY_BLUETOOTH_BATTERY_LEVEL) else { continue };
        if ty != DEVPROP_TYPE_BYTE || buf.is_empty() || buf[0] > 100 {
            continue;
        }
        with_level += 1;
        let percent = buf[0];
        let name = property(list, &data, &DEVPKEY_Device_FriendlyName)
            .filter(|(ty, _)| *ty == DEVPROP_TYPE_STRING)
            .map(|(_, buf)| {
                let units: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
                String::from_utf16_lossy(&units[..end]).trim().to_string()
            })
            .unwrap_or_default();
        if name.is_empty() || name.to_lowercase().contains("airpods") {
            continue;
        }
        // Base names: an entry already found may carry a folded-in detail
        // suffix ("Buds Pro (L 80%, R 75%)") the Bluetooth node name lacks.
        if already.iter().any(|d| base_name(&d.name).eq_ignore_ascii_case(&name)) {
            continue;
        }
        if out.iter().any(|d: &DeviceBattery| base_name(&d.name).eq_ignore_ascii_case(&name)) {
            continue;
        }
        out.push(DeviceBattery {
            kind: crate::infer_kind(&name, None),
            name,
            brand: Brand::Bluetooth,
            link: Link::Bluetooth,
            percent: Some(percent),
            charging: None,
            buds: None,
            product_id: None,
            updated: SystemTime::now(),
        });
    }
    // SAFETY: list is open and no longer used.
    unsafe { SetupDiDestroyDeviceInfoList(list) };
    diag.notes.push(format!(
        "蓝牙设备节点 {seen_nodes} 个，带电量属性 {with_level} 个，显示 {} 个",
        out.len()
    ));
    (out, diag)
}
