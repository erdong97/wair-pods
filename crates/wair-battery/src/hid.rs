//! Windows HID enumeration and the Logitech/Razer queries over it.
//!
//! Every present HID interface is opened (shared, overlapped) and identified by vendor
//! id; only Logitech and Razer interfaces are queried. Opening can fail for interfaces
//! Windows keeps for itself (keyboards/mice input collections) — those are skipped.

use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidD_GetProductString, HidD_SetFeature, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::core::GUID;

use crate::logitech;
use crate::razer;
use crate::{Brand, DeviceBattery, Link};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const OPEN_EXISTING: u32 = 3;
const WAIT_OBJECT_0: u32 = 0;
const REPLY_TIMEOUT: Duration = Duration::from_millis(450);

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and open.
        unsafe { CloseHandle(self.0) };
    }
}

/// One opened HID interface.
struct Interface {
    handle: Handle,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    input_len: usize,
    output_len: usize,
    feature_len: usize,
    product: String,
}

/// Paths of all present HID device interfaces.
fn interface_paths() -> Vec<Vec<u16>> {
    let mut guid = GUID::from_u128(0);
    // SAFETY: guid is a valid out pointer.
    unsafe { HidD_GetHidGuid(&mut guid) };
    // SAFETY: guid outlives the call; the returned list is destroyed below.
    let list = unsafe {
        SetupDiGetClassDevsW(&guid, ptr::null(), ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
    };
    if list == INVALID_HANDLE_VALUE as isize {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for index in 0..512u32 {
        let mut data = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        // SAFETY: list is open, data is sized.
        if unsafe { SetupDiEnumDeviceInterfaces(list, ptr::null(), &guid, index, &mut data) } == 0 {
            break;
        }
        let mut required: u32 = 0;
        // SAFETY: first call asks for the size; null detail with 0 length is the documented probe.
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(list, &data, ptr::null_mut(), 0, &mut required, ptr::null_mut())
        };
        if required == 0 {
            continue;
        }
        let mut buf = vec![0u8; required as usize];
        let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
        // SAFETY: buf holds `required` bytes; cbSize is the fixed part's size (8 on 64-bit,
        // 6 on 32-bit) as the API expects, not the whole buffer.
        unsafe {
            (*detail).cbSize = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
            if SetupDiGetDeviceInterfaceDetailW(list, &data, detail, required, &mut required, ptr::null_mut()) == 0 {
                continue;
            }
            let path_ptr = ptr::addr_of!((*detail).DevicePath) as *const u16;
            let mut len = 0usize;
            while *path_ptr.add(len) != 0 {
                len += 1;
            }
            paths.push(std::slice::from_raw_parts(path_ptr, len + 1).to_vec());
        }
    }
    // SAFETY: list is open and no longer used.
    unsafe { SetupDiDestroyDeviceInfoList(list) };
    paths
}

fn open_interface(path: &[u16]) -> Option<Interface> {
    // SAFETY: path is NUL-terminated; the handle is owned by the returned Interface.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let handle = Handle(handle);
    let mut attrs = HIDD_ATTRIBUTES { Size: size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
    // SAFETY: handle is open, attrs is sized.
    if unsafe { HidD_GetAttributes(handle.0, &mut attrs) } == 0 {
        return None;
    }
    if attrs.VendorID != logitech::VENDOR_ID && attrs.VendorID != razer::VENDOR_ID {
        return None;
    }
    let (mut usage_page, mut input_len, mut output_len, mut feature_len) = (0u16, 0usize, 0usize, 0usize);
    let mut preparsed = ptr::null_mut();
    // SAFETY: handle is open; preparsed is freed below when set.
    if unsafe { HidD_GetPreparsedData(handle.0, &mut preparsed) } != 0 && !preparsed.is_null() {
        let mut caps = HIDP_CAPS::default();
        // SAFETY: preparsed came from HidD_GetPreparsedData.
        if unsafe { HidP_GetCaps(preparsed, &mut caps) } >= 0 {
            usage_page = caps.UsagePage;
            input_len = caps.InputReportByteLength as usize;
            output_len = caps.OutputReportByteLength as usize;
            feature_len = caps.FeatureReportByteLength as usize;
        }
        // SAFETY: preparsed is ours to free.
        unsafe { HidD_FreePreparsedData(preparsed) };
    }
    let mut name_buf = [0u16; 128];
    // SAFETY: handle is open; buffer length is in bytes as the API expects.
    let got = unsafe {
        HidD_GetProductString(handle.0, name_buf.as_mut_ptr() as *mut c_void, (name_buf.len() * 2) as u32)
    };
    let product = if got != 0 {
        let end = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
        String::from_utf16_lossy(&name_buf[..end]).trim().to_string()
    } else {
        String::new()
    };
    Some(Interface {
        handle,
        vendor_id: attrs.VendorID,
        product_id: attrs.ProductID,
        usage_page,
        input_len,
        output_len,
        feature_len,
        product,
    })
}

/// Writes one output report (padded to the interface's report length) and reads replies
/// until `accept` matches one, an error for `device_index` arrives, or time runs out.
/// Notifications and other slots' traffic are skipped.
fn logitech_exchange(
    iface: &Interface,
    request: &[u8; logitech::SHORT_LEN],
    device_index: u8,
    accept: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let out_len = iface.output_len.max(logitech::SHORT_LEN);
    let mut out = vec![0u8; out_len];
    out[..logitech::SHORT_LEN].copy_from_slice(request);
    if !write_overlapped(iface.handle.0, &out) {
        return None;
    }
    let in_len = iface.input_len.max(logitech::LONG_LEN);
    let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        let report = read_overlapped(iface.handle.0, in_len, left)?;
        if accept(&report) {
            return Some(report);
        }
        if logitech::is_error(&report, device_index) {
            return None;
        }
        // Anything else (notifications, other slots) is not our answer; keep waiting.
    }
}

fn overlapped() -> Option<(OVERLAPPED, Handle)> {
    // SAFETY: a fresh manual-reset event, owned by the returned Handle.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return None;
    }
    // SAFETY: zero is a valid OVERLAPPED.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event;
    Some((ov, Handle(event)))
}

fn write_overlapped(handle: HANDLE, buf: &[u8]) -> bool {
    let Some((mut ov, _event)) = overlapped() else { return false };
    let mut written: u32 = 0;
    // SAFETY: handle is open; buf and ov outlive the wait below.
    let ok = unsafe {
        WriteFile(handle, buf.as_ptr(), buf.len() as u32, &mut written, &mut ov)
    };
    if ok != 0 {
        return true;
    }
    // SAFETY: ov.hEvent is the event from overlapped().
    if unsafe { WaitForSingleObject(ov.hEvent, 500) } != WAIT_OBJECT_0 {
        // SAFETY: cancelling our own pending I/O on an open handle.
        unsafe { CancelIoEx(handle, &ov) };
        return false;
    }
    true
}

fn read_overlapped(handle: HANDLE, len: usize, timeout: Duration) -> Option<Vec<u8>> {
    let Some((mut ov, _event)) = overlapped() else { return None };
    let mut buf = vec![0u8; len];
    let mut read: u32 = 0;
    // SAFETY: handle is open; buf and ov outlive the wait below.
    let ok = unsafe { ReadFile(handle, buf.as_mut_ptr(), len as u32, &mut read, &mut ov) };
    if ok == 0 {
        // SAFETY: ov.hEvent is the event from overlapped().
        if unsafe { WaitForSingleObject(ov.hEvent, timeout.as_millis() as u32) } != WAIT_OBJECT_0 {
            // SAFETY: cancelling our own pending I/O on an open handle.
            unsafe { CancelIoEx(handle, &ov) };
            return None;
        }
        // SAFETY: the I/O completed; read is updated by the call.
        if unsafe { GetOverlappedResult(handle, &ov, &mut read, 0) } == 0 {
            return None;
        }
    }
    buf.truncate(read as usize);
    if buf.is_empty() { None } else { Some(buf) }
}

/// Queries one Logitech device index on one interface: discover the battery feature
/// (Unified first), then read it.
fn logitech_reading(iface: &Interface, device_index: u8) -> Option<logitech::Reading> {
    for (feature_id, function) in [(logitech::FEATURE_UNIFIED_BATTERY, 1u8), (logitech::FEATURE_BATTERY_STATUS, 0u8)] {
        let req = logitech::get_feature_request(device_index, feature_id);
        let reply = logitech_exchange(iface, &req, device_index, |r| {
            logitech::parse_feature_index(r, device_index).is_some()
                || logitech::is_reply(r, device_index, 0, 0)
        });
        let Some(index) = reply.and_then(|r| logitech::parse_feature_index(&r, device_index)) else {
            continue;
        };
        let req = logitech::short_request(device_index, index, function, &[]);
        let reply = logitech_exchange(iface, &req, device_index, |r| {
            logitech::is_reply(r, device_index, index, function)
        })?;
        let reading = if feature_id == logitech::FEATURE_UNIFIED_BATTERY {
            logitech::parse_unified_battery(&reply, device_index, index)
        } else {
            logitech::parse_battery_status(&reply, device_index, index)
        };
        if reading.is_some() {
            return reading;
        }
    }
    None
}

fn scan_logitech(interfaces: &[Interface], out: &mut Vec<DeviceBattery>) {
    // The vendor collection (usage page 0xFF00) carries HID++; try those first.
    let mut candidates: Vec<&Interface> = interfaces.iter().filter(|i| i.vendor_id == logitech::VENDOR_ID).collect();
    candidates.sort_by_key(|i| i.usage_page != 0xFF00);
    let mut seen: Vec<(u16, u8)> = Vec::new();
    for iface in candidates {
        if iface.output_len == 0 && iface.feature_len == 0 {
            continue;
        }
        let receiver = logitech::is_receiver(iface.product_id);
        let indexes: &[u8] = if receiver { &[1, 2, 3, 4, 5, 6] } else { &[0xFF, 1] };
        for &index in indexes {
            if seen.contains(&(iface.product_id, index)) {
                continue;
            }
            let Some(reading) = logitech_reading(iface, index) else { continue };
            seen.push((iface.product_id, index));
            let name = if receiver {
                format!("Logitech device (receiver slot {index})")
            } else if iface.product.is_empty() {
                "Logitech device".to_string()
            } else {
                iface.product.clone()
            };
            out.push(DeviceBattery {
                name,
                brand: Brand::Logitech,
                link: if receiver { Link::Receiver(Some(index)) } else { Link::Bluetooth },
                percent: Some(reading.percent),
                charging: Some(reading.charging),
                product_id: Some(iface.product_id),
                updated: SystemTime::now(),
            });
            if !receiver {
                break; // one direct device per interface
            }
        }
    }
}

/// One Razer feature-report exchange: set the request, wait a beat, get the answer.
/// The buffer carries a leading report-id byte (0) as Windows feature reports require.
fn razer_exchange(iface: &Interface, report: &[u8; razer::REPORT_LEN]) -> Option<Vec<u8>> {
    let len = iface.feature_len.max(razer::REPORT_LEN + 1);
    let mut buf = vec![0u8; len];
    buf[1..1 + razer::REPORT_LEN].copy_from_slice(report);
    // SAFETY: handle is open; buf is the feature report.
    if unsafe { HidD_SetFeature(iface.handle.0, buf.as_mut_ptr() as *mut c_void, len as u32) } == 0 {
        return None;
    }
    std::thread::sleep(Duration::from_millis(60));
    let mut answer = vec![0u8; len];
    // SAFETY: handle is open; answer is sized for the feature report.
    if unsafe { HidD_GetFeature(iface.handle.0, answer.as_mut_ptr() as *mut c_void, len as u32) } == 0 {
        return None;
    }
    // Some stacks return the report without the id byte; normalise by looking for the
    // command echo at offset 6 (no id) or 7 (with id).
    if answer.len() > razer::REPORT_LEN && answer[7] == report[6] {
        Some(answer[1..1 + razer::REPORT_LEN].to_vec())
    } else {
        answer.truncate(razer::REPORT_LEN);
        Some(answer)
    }
}

fn scan_razer(interfaces: &[Interface], out: &mut Vec<DeviceBattery>) {
    let mut seen: Vec<u16> = Vec::new();
    for iface in interfaces.iter().filter(|i| i.vendor_id == razer::VENDOR_ID) {
        if seen.contains(&iface.product_id) || iface.feature_len < razer::REPORT_LEN {
            continue;
        }
        let known = razer::known_model(iface.product_id);
        let mut tids: Vec<u8> = Vec::new();
        if let Some((_, tid)) = known {
            tids.push(tid);
        }
        for tid in razer::TRANSACTION_IDS {
            if !tids.contains(tid) {
                tids.push(*tid);
            }
        }
        for tid in tids {
            let req = razer::request(tid, razer::CLASS_BATTERY, razer::CMD_GET_BATTERY_LEVEL, &[0, 0]);
            let Some(answer) = razer_exchange(iface, &req) else { continue };
            let Some(percent) = razer::parse_battery_level(&answer) else { continue };
            let charging = razer_exchange(
                iface,
                &razer::request(tid, razer::CLASS_BATTERY, razer::CMD_GET_CHARGING_STATE, &[0, 0]),
            )
            .and_then(|a| razer::parse_charging(&a));
            seen.push(iface.product_id);
            let name = match known {
                Some((name, _)) => name.to_string(),
                None if !iface.product.is_empty() => iface.product.clone(),
                None => format!("Razer device (PID {:04X})", iface.product_id),
            };
            out.push(DeviceBattery {
                name,
                brand: Brand::Razer,
                link: Link::Receiver(None),
                percent: Some(percent),
                charging,
                product_id: Some(iface.product_id),
                updated: SystemTime::now(),
            });
            break;
        }
    }
}

/// One HID pass: Logitech and Razer devices that answer.
pub fn scan_hid() -> Vec<DeviceBattery> {
    let interfaces: Vec<Interface> = interface_paths().iter().filter_map(|p| open_interface(p)).collect();
    let mut out = Vec::new();
    scan_logitech(&interfaces, &mut out);
    scan_razer(&interfaces, &mut out);
    out
}
