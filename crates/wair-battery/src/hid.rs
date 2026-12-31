//! Windows HID enumeration and the Logitech/Razer/generic queries over it.
//!
//! Every present HID interface is enumerated and recorded in the diagnostics, whatever
//! its vendor: an empty device list must still explain itself. Opening falls back
//! read/write → read-only → zero access (Windows refuses write opens on the protected
//! mouse/keyboard collections, and vendor collections may be held by other software;
//! zero access still allows attributes/caps/product string and usually feature
//! reports). Only Logitech and Razer interfaces get vendor queries; other interfaces
//! are tried for a standard HID battery-strength value.

use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_VALUE_CAPS, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature,
    HidD_GetHidGuid, HidD_GetInputReport, HidD_GetPreparsedData, HidD_GetProductString, HidD_SetFeature,
    HidP_Feature, HidP_GetCaps, HidP_GetUsageValue, HidP_GetValueCaps, HidP_Input,
};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::core::GUID;

use crate::logitech;
use crate::razer;
use crate::{Access, Brand, DeviceBattery, InterfaceDiag, Link};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const FILE_SHARE_DELETE: u32 = 0x4;
const OPEN_EXISTING: u32 = 3;
const WAIT_OBJECT_0: u32 = 0;
const REPLY_TIMEOUT: Duration = Duration::from_millis(450);

/// Standard HID battery usages: Generic Device Controls (0x06) Battery Strength (0x20),
/// the one Bluetooth HID devices report; Power Device (0x84) RemainingCapacity (0x66)
/// and Battery System page (0x85) as secondary signals.
const BATTERY_USAGES: &[(u16, u16)] = &[(0x06, 0x20), (0x84, 0x66)];

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and open.
        unsafe { CloseHandle(self.0) };
    }
}

/// A standard battery value found in an interface's report descriptor.
#[derive(Clone, Copy)]
struct BatteryCap {
    feature: bool,
    report_id: u8,
    usage_page: u16,
    usage: u16,
    logical_min: i32,
    logical_max: i32,
}

/// One opened HID interface; `diag` is its row in the diagnostics list.
struct Interface {
    handle: Handle,
    preparsed: isize,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    input_len: usize,
    output_len: usize,
    feature_len: usize,
    product: String,
    battery_caps: Vec<BatteryCap>,
    diag: usize,
}

impl Drop for Interface {
    fn drop(&mut self) {
        if self.preparsed != 0 {
            // SAFETY: preparsed came from HidD_GetPreparsedData and is ours.
            unsafe { HidD_FreePreparsedData(self.preparsed) };
        }
    }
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

/// Opens one interface, recording the outcome in `diag`. `None` only when even zero
/// access fails or attributes cannot be read; the diagnostic row stays either way.
fn open_interface(path: &[u16], diag: &mut InterfaceDiag, diag_index: usize) -> Option<Interface> {
    let attempts = [
        (GENERIC_READ | GENERIC_WRITE, Access::ReadWrite, "读写"),
        (GENERIC_READ, Access::ReadOnly, "只读"),
        (0, Access::ZeroAccess, "零权限"),
    ];
    let mut opened: Option<(Handle, Access)> = None;
    for (access_mask, access, label) in attempts {
        // SAFETY: path is NUL-terminated; the handle is owned by the returned Interface.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                access_mask,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            opened = Some((Handle(handle), access));
            break;
        }
        // SAFETY: plain last-error read right after the failed call.
        let err = unsafe { GetLastError() };
        diag.notes.push(format!("{label}打开失败（错误 {err}）"));
    }
    let Some((handle, access)) = opened else {
        diag.access = Access::Failed;
        return None;
    };
    diag.access = access;
    let mut attrs = HIDD_ATTRIBUTES { Size: size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
    // SAFETY: handle is open, attrs is sized.
    if !unsafe { HidD_GetAttributes(handle.0, &mut attrs) } {
        diag.notes.push("读不到设备属性（VID/PID）".to_string());
        return None;
    }
    diag.vendor_id = Some(attrs.VendorID);
    diag.product_id = Some(attrs.ProductID);
    let (mut usage_page, mut usage, mut input_len, mut output_len, mut feature_len) =
        (0u16, 0u16, 0usize, 0usize, 0usize);
    let mut battery_caps: Vec<BatteryCap> = Vec::new();
    let mut preparsed: isize = 0;
    // SAFETY: handle is open; preparsed is kept in the Interface and freed on drop.
    if unsafe { HidD_GetPreparsedData(handle.0, &mut preparsed) } && preparsed != 0 {
        let mut caps = HIDP_CAPS::default();
        // SAFETY: preparsed came from HidD_GetPreparsedData.
        if unsafe { HidP_GetCaps(preparsed, &mut caps) } >= 0 {
            usage_page = caps.UsagePage;
            usage = caps.Usage;
            input_len = caps.InputReportByteLength as usize;
            output_len = caps.OutputReportByteLength as usize;
            feature_len = caps.FeatureReportByteLength as usize;
            for (report_type, count, feature) in [
                (HidP_Input, caps.NumberInputValueCaps, false),
                (HidP_Feature, caps.NumberFeatureValueCaps, true),
            ] {
                if count == 0 {
                    continue;
                }
                let mut value_caps = vec![HIDP_VALUE_CAPS::default(); count as usize];
                let mut len = count;
                // SAFETY: buffer holds `count` caps, preparsed is valid.
                let status = unsafe { HidP_GetValueCaps(report_type, value_caps.as_mut_ptr(), &mut len, preparsed) };
                if status < 0 {
                    continue;
                }
                for cap in value_caps.iter().take(len as usize) {
                    // SAFETY: union read; IsRange says which arm is live.
                    let (usage_min, usage_max) = if cap.IsRange {
                        unsafe { (cap.Anonymous.Range.UsageMin, cap.Anonymous.Range.UsageMax) }
                    } else {
                        let u = unsafe { cap.Anonymous.NotRange.Usage };
                        (u, u)
                    };
                    for &(page, wanted) in BATTERY_USAGES {
                        if cap.UsagePage == page && usage_min <= wanted && wanted <= usage_max {
                            battery_caps.push(BatteryCap {
                                feature,
                                report_id: cap.ReportID,
                                usage_page: page,
                                usage: wanted,
                                logical_min: cap.LogicalMin,
                                logical_max: cap.LogicalMax,
                            });
                        }
                    }
                    if cap.UsagePage == 0x85 {
                        diag.notes.push(format!("描述符含 Battery System 页用量 0x{usage_min:02X}"));
                    }
                }
            }
        }
    } else {
        preparsed = 0;
        diag.notes.push("读不到报告描述符".to_string());
    }
    if !battery_caps.is_empty() {
        diag.notes.push(format!("描述符含标准电量用量（{} 处）", battery_caps.len()));
    }
    diag.usage_page = usage_page;
    diag.usage = usage;
    diag.input_len = input_len;
    diag.output_len = output_len;
    diag.feature_len = feature_len;
    let mut name_buf = [0u16; 128];
    // SAFETY: handle is open; buffer length is in bytes as the API expects.
    let got = unsafe {
        HidD_GetProductString(handle.0, name_buf.as_mut_ptr() as *mut c_void, (name_buf.len() * 2) as u32)
    };
    let product = if got {
        let end = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
        String::from_utf16_lossy(&name_buf[..end]).trim().to_string()
    } else {
        String::new()
    };
    diag.product = product.clone();
    Some(Interface {
        handle,
        preparsed,
        vendor_id: attrs.VendorID,
        product_id: attrs.ProductID,
        usage_page,
        input_len,
        output_len,
        feature_len,
        product,
        battery_caps,
        diag: diag_index,
    })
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

fn write_overlapped(handle: HANDLE, buf: &[u8]) -> Result<(), String> {
    let Some((mut ov, _event)) = overlapped() else { return Err("建事件失败".into()) };
    let mut written: u32 = 0;
    // SAFETY: handle is open; buf and ov outlive the wait below.
    let ok = unsafe { WriteFile(handle, buf.as_ptr(), buf.len() as u32, &mut written, &mut ov) };
    if ok != 0 {
        return Ok(());
    }
    // SAFETY: plain last-error read; 997 = ERROR_IO_PENDING, the normal overlapped path.
    let err = unsafe { GetLastError() };
    if err != 997 {
        return Err(format!("写报告失败（错误 {err}）"));
    }
    // SAFETY: ov.hEvent is the event from overlapped().
    if unsafe { WaitForSingleObject(ov.hEvent, 500) } != WAIT_OBJECT_0 {
        // SAFETY: cancelling our own pending I/O on an open handle.
        unsafe { CancelIoEx(handle, &ov) };
        return Err("写报告超时".into());
    }
    Ok(())
}

fn read_overlapped(handle: HANDLE, len: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    let Some((mut ov, _event)) = overlapped() else { return Err("建事件失败".into()) };
    let mut buf = vec![0u8; len];
    let mut read: u32 = 0;
    // SAFETY: handle is open; buf and ov outlive the wait below.
    let ok = unsafe { ReadFile(handle, buf.as_mut_ptr(), len as u32, &mut read, &mut ov) };
    if ok == 0 {
        // SAFETY: plain last-error read; 997 = ERROR_IO_PENDING.
        let err = unsafe { GetLastError() };
        if err != 997 {
            return Err(format!("读报告失败（错误 {err}）"));
        }
        // SAFETY: ov.hEvent is the event from overlapped().
        if unsafe { WaitForSingleObject(ov.hEvent, timeout.as_millis() as u32) } != WAIT_OBJECT_0 {
            // SAFETY: cancelling our own pending I/O on an open handle.
            unsafe { CancelIoEx(handle, &ov) };
            return Err("等回复超时".into());
        }
        // SAFETY: the I/O completed; read is updated by the call.
        if unsafe { GetOverlappedResult(handle, &ov, &mut read, 0) } == 0 {
            return Err("读报告结果失败".into());
        }
    }
    buf.truncate(read as usize);
    if buf.is_empty() { Err("读到空报告".into()) } else { Ok(buf) }
}

/// One Logitech exchange over output/input reports. The buffer lengths are the
/// collection's own report lengths (Windows rejects other lengths); a 20-byte
/// collection gets the long-report form of the request.
fn logitech_exchange_output(
    iface: &Interface,
    request: &[u8; logitech::SHORT_LEN],
    device_index: u8,
    accept: &impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>, String> {
    if iface.output_len == 0 {
        return Err("无输出报告".into());
    }
    let mut out = vec![0u8; iface.output_len];
    let copy = logitech::SHORT_LEN.min(iface.output_len);
    out[..copy].copy_from_slice(&request[..copy]);
    if iface.output_len >= logitech::LONG_LEN {
        out[0] = logitech::REPORT_LONG;
    }
    write_overlapped(iface.handle.0, &out)?;
    if iface.input_len == 0 {
        return Err("无输入报告".into());
    }
    let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err("等回复超时".into());
        }
        let report = read_overlapped(iface.handle.0, iface.input_len, left)?;
        if accept(&report) {
            return Ok(report);
        }
        if logitech::is_error(&report, device_index) {
            return Err(format!("设备回错误包 {:02X?}", &report[..report.len().min(7)]));
        }
        // Anything else (notifications, other slots) is not our answer; keep waiting.
    }
}

/// The same exchange over the feature-report channel, for collections that do not
/// take output reports (or handles opened without write access).
fn logitech_exchange_feature(
    iface: &Interface,
    request: &[u8; logitech::SHORT_LEN],
    device_index: u8,
    accept: &impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>, String> {
    if iface.feature_len == 0 {
        return Err("无 feature 报告".into());
    }
    let len = iface.feature_len.max(logitech::LONG_LEN);
    let mut buf = vec![0u8; len];
    buf[..logitech::SHORT_LEN].copy_from_slice(request);
    if len >= logitech::LONG_LEN {
        buf[0] = logitech::REPORT_LONG;
    }
    // SAFETY: handle is open; buf is the feature report.
    if !unsafe { HidD_SetFeature(iface.handle.0, buf.as_mut_ptr() as *mut c_void, len as u32) } {
        // SAFETY: plain last-error read.
        return Err(format!("SetFeature 失败（错误 {}）", unsafe { GetLastError() }));
    }
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(60));
        let mut answer = vec![0u8; len];
        answer[0] = buf[0];
        // SAFETY: handle is open; answer is sized for the feature report.
        if !unsafe { HidD_GetFeature(iface.handle.0, answer.as_mut_ptr() as *mut c_void, len as u32) } {
            // SAFETY: plain last-error read.
            return Err(format!("GetFeature 失败（错误 {}）", unsafe { GetLastError() }));
        }
        if accept(&answer) {
            return Ok(answer);
        }
        if logitech::is_error(&answer, device_index) {
            return Err(format!("设备回错误包 {:02X?}", &answer[..answer.len().min(7)]));
        }
    }
    Err("feature 通道无匹配回复".into())
}

/// Output channel first, feature channel as the fallback; both reasons are kept.
fn logitech_exchange(
    iface: &Interface,
    request: &[u8; logitech::SHORT_LEN],
    device_index: u8,
    accept: impl Fn(&[u8]) -> bool,
) -> Result<Vec<u8>, String> {
    match logitech_exchange_output(iface, request, device_index, &accept) {
        Ok(reply) => Ok(reply),
        Err(output_reason) => match logitech_exchange_feature(iface, request, device_index, &accept) {
            Ok(reply) => Ok(reply),
            Err(feature_reason) => Err(format!("输出通道：{output_reason}；feature 通道：{feature_reason}")),
        },
    }
}

/// Queries one Logitech device index on one interface: discover the battery feature
/// (Unified first), then read it. Every step's outcome lands in `notes`.
fn logitech_reading(iface: &Interface, device_index: u8, notes: &mut Vec<String>) -> Option<logitech::Reading> {
    for (feature_id, function) in [(logitech::FEATURE_UNIFIED_BATTERY, 1u8), (logitech::FEATURE_BATTERY_STATUS, 0u8)] {
        let req = logitech::get_feature_request(device_index, feature_id);
        let reply = logitech_exchange(iface, &req, device_index, |r| {
            logitech::parse_feature_index(r, device_index).is_some() || logitech::is_reply(r, device_index, 0, 0)
        });
        let reply = match reply {
            Ok(reply) => reply,
            Err(reason) => {
                notes.push(format!("槽位 0x{device_index:02X} 查功能 0x{feature_id:04X}：{reason}"));
                continue;
            }
        };
        let Some(index) = logitech::parse_feature_index(&reply, device_index) else {
            notes.push(format!("槽位 0x{device_index:02X} 无功能 0x{feature_id:04X}"));
            continue;
        };
        let req = logitech::short_request(device_index, index, function, &[]);
        let reply = match logitech_exchange(iface, &req, device_index, |r| {
            logitech::is_reply(r, device_index, index, function)
        }) {
            Ok(reply) => reply,
            Err(reason) => {
                notes.push(format!("槽位 0x{device_index:02X} 读电量：{reason}"));
                continue;
            }
        };
        let reading = if feature_id == logitech::FEATURE_UNIFIED_BATTERY {
            logitech::parse_unified_battery(&reply, device_index, index)
        } else {
            logitech::parse_battery_status(&reply, device_index, index)
        };
        match reading {
            Some(reading) => {
                notes.push(format!("槽位 0x{device_index:02X} 读到电量 {}%", reading.percent));
                return Some(reading);
            }
            None => notes.push(format!("槽位 0x{device_index:02X} 回复解析不出电量：{:02X?}", &reply[..reply.len().min(7)])),
        }
    }
    None
}

fn scan_logitech(interfaces: &[Interface], diags: &mut [InterfaceDiag], out: &mut Vec<DeviceBattery>) {
    // The vendor collection (usage page 0xFF00) carries HID++; try those first.
    let mut candidates: Vec<&Interface> = interfaces.iter().filter(|i| i.vendor_id == logitech::VENDOR_ID).collect();
    candidates.sort_by_key(|i| i.usage_page != 0xFF00);
    if candidates.is_empty() {
        return;
    }
    let mut seen: Vec<(u16, u8)> = Vec::new();
    for iface in candidates {
        let receiver = logitech::is_receiver(iface.product_id);
        if iface.output_len == 0 && iface.feature_len == 0 {
            diags[iface.diag].notes.push("罗技接口无输出/feature 报告，跳过查询".to_string());
            continue;
        }
        let indexes: &[u8] = if receiver { &[1, 2, 3, 4, 5, 6, 0xFF] } else { &[0xFF, 1] };
        for &index in indexes {
            if seen.contains(&(iface.product_id, index)) {
                continue;
            }
            let mut notes = Vec::new();
            let reading = logitech_reading(iface, index, &mut notes);
            diags[iface.diag].notes.extend(notes);
            let Some(reading) = reading else { continue };
            seen.push((iface.product_id, index));
            let name = if receiver && index != 0xFF {
                format!("Logitech device (receiver slot {index})")
            } else if iface.product.is_empty() {
                "Logitech device".to_string()
            } else {
                iface.product.clone()
            };
            out.push(DeviceBattery {
                kind: crate::infer_kind(&name, None),
                name,
                brand: Brand::Logitech,
                link: if receiver && index != 0xFF { Link::Receiver(Some(index)) } else { Link::Bluetooth },
                percent: Some(reading.percent),
                charging: Some(reading.charging),
                buds: None,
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
fn razer_exchange(iface: &Interface, report: &[u8; razer::REPORT_LEN]) -> Result<Vec<u8>, String> {
    let len = iface.feature_len.max(razer::REPORT_LEN + 1);
    let mut buf = vec![0u8; len];
    buf[1..1 + razer::REPORT_LEN].copy_from_slice(report);
    // SAFETY: handle is open; buf is the feature report.
    if !unsafe { HidD_SetFeature(iface.handle.0, buf.as_mut_ptr() as *mut c_void, len as u32) } {
        // SAFETY: plain last-error read.
        return Err(format!("SetFeature 失败（错误 {}）", unsafe { GetLastError() }));
    }
    std::thread::sleep(Duration::from_millis(60));
    let mut answer = vec![0u8; len];
    // SAFETY: handle is open; answer is sized for the feature report.
    if !unsafe { HidD_GetFeature(iface.handle.0, answer.as_mut_ptr() as *mut c_void, len as u32) } {
        // SAFETY: plain last-error read.
        return Err(format!("GetFeature 失败（错误 {}）", unsafe { GetLastError() }));
    }
    // Some stacks return the report without the id byte; normalise by looking for the
    // command echo at offset 6 (no id) or 7 (with id).
    if answer.len() > razer::REPORT_LEN && answer[7] == report[6] {
        Ok(answer[1..1 + razer::REPORT_LEN].to_vec())
    } else {
        answer.truncate(razer::REPORT_LEN);
        Ok(answer)
    }
}

fn scan_razer(interfaces: &[Interface], diags: &mut [InterfaceDiag], out: &mut Vec<DeviceBattery>) {
    let mut seen: Vec<u16> = Vec::new();
    for iface in interfaces.iter().filter(|i| i.vendor_id == razer::VENDOR_ID) {
        if seen.contains(&iface.product_id) {
            continue;
        }
        if iface.feature_len < razer::REPORT_LEN {
            diags[iface.diag].notes.push(format!(
                "雷蛇接口 feature 报告只有 {} 字节（需 {}），跳过查询",
                iface.feature_len,
                razer::REPORT_LEN
            ));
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
            let answer = match razer_exchange(iface, &req) {
                Ok(answer) => answer,
                Err(reason) => {
                    diags[iface.diag].notes.push(format!("雷蛇 tid 0x{tid:02X}：{reason}"));
                    continue;
                }
            };
            let Some(percent) = razer::parse_battery_level(&answer) else {
                diags[iface.diag].notes.push(format!(
                    "雷蛇 tid 0x{tid:02X} 回复状态 0x{:02X}，解析不出电量",
                    answer.first().copied().unwrap_or(0)
                ));
                continue;
            };
            diags[iface.diag].notes.push(format!("雷蛇 tid 0x{tid:02X} 读到电量 {percent}%"));
            let charging = razer_exchange(
                iface,
                &razer::request(tid, razer::CLASS_BATTERY, razer::CMD_GET_CHARGING_STATE, &[0, 0]),
            )
            .ok()
            .and_then(|a| razer::parse_charging(&a));
            seen.push(iface.product_id);
            let name = match known {
                Some((name, _)) => name.to_string(),
                None if !iface.product.is_empty() => iface.product.clone(),
                None => format!("Razer device (PID {:04X})", iface.product_id),
            };
            out.push(DeviceBattery {
                kind: crate::infer_kind(&name, None),
                name,
                brand: Brand::Razer,
                link: Link::Receiver(None),
                percent: Some(percent),
                charging,
                buds: None,
                product_id: Some(iface.product_id),
                updated: SystemTime::now(),
            });
            break;
        }
    }
}

/// Generic fallback: a standard HID battery-strength value from the report descriptor,
/// read through HidP so the bit layout is the descriptor's, not a guess.
fn scan_generic(interfaces: &[Interface], diags: &mut [InterfaceDiag], out: &mut Vec<DeviceBattery>) {
    for iface in interfaces {
        if iface.vendor_id == logitech::VENDOR_ID || iface.vendor_id == razer::VENDOR_ID {
            continue;
        }
        if iface.battery_caps.is_empty() || iface.preparsed == 0 {
            continue;
        }
        if out.iter().any(|d| d.product_id == Some(iface.product_id) && d.name == iface.product) {
            continue;
        }
        let mut found: Option<u8> = None;
        for cap in &iface.battery_caps {
            let len = if cap.feature { iface.feature_len } else { iface.input_len };
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            buf[0] = cap.report_id;
            // SAFETY: handle open, buf sized to the collection's report length.
            let ok = unsafe {
                if cap.feature {
                    HidD_GetFeature(iface.handle.0, buf.as_mut_ptr() as *mut c_void, len as u32)
                } else {
                    HidD_GetInputReport(iface.handle.0, buf.as_mut_ptr() as *mut c_void, len as u32)
                }
            };
            if !ok {
                // SAFETY: plain last-error read.
                let err = unsafe { GetLastError() };
                diags[iface.diag].notes.push(format!(
                    "标准电量{}报告读取失败（错误 {err}）",
                    if cap.feature { " feature " } else { " input " }
                ));
                continue;
            }
            let mut value: u32 = 0;
            // SAFETY: preparsed valid, buf holds the report just read.
            let status = unsafe {
                HidP_GetUsageValue(
                    if cap.feature { HidP_Feature } else { HidP_Input },
                    cap.usage_page,
                    0,
                    cap.usage,
                    &mut value,
                    iface.preparsed,
                    buf.as_ptr(),
                    len as u32,
                )
            };
            if status < 0 {
                diags[iface.diag].notes.push(format!("标准电量用量解析失败（状态 0x{status:08X}）"));
                continue;
            }
            let (min, max) = (cap.logical_min, cap.logical_max);
            let percent = if max > min {
                (((value as i64 - min as i64) * 100) / (max as i64 - min as i64)).clamp(0, 100) as u8
            } else {
                (value.min(100)) as u8
            };
            diags[iface.diag].notes.push(format!("标准电量用量读到 {percent}%（原值 {value}，范围 {min}–{max}）"));
            found = Some(percent);
            break;
        }
        if let Some(percent) = found {
            let name = if iface.product.is_empty() {
                format!("HID device ({:04X}:{:04X})", iface.vendor_id, iface.product_id)
            } else {
                iface.product.clone()
            };
            out.push(DeviceBattery {
                kind: crate::infer_kind(&name, None),
                name,
                brand: Brand::Generic,
                link: Link::Usb,
                percent: Some(percent),
                charging: None,
                buds: None,
                product_id: Some(iface.product_id),
                updated: SystemTime::now(),
            });
        }
    }
}

/// One HID pass: every interface diagnosed, Logitech/Razer/generic devices that answer.
pub fn scan_hid() -> (Vec<DeviceBattery>, Vec<InterfaceDiag>) {
    let mut diags: Vec<InterfaceDiag> = Vec::new();
    let mut interfaces: Vec<Interface> = Vec::new();
    for path in interface_paths() {
        let index = diags.len();
        diags.push(InterfaceDiag::default());
        if let Some(iface) = open_interface(&path, &mut diags[index], index) {
            interfaces.push(iface);
        }
    }
    let mut out = Vec::new();
    scan_logitech(&interfaces, &mut diags, &mut out);
    scan_razer(&interfaces, &mut diags, &mut out);
    scan_generic(&interfaces, &mut diags, &mut out);
    (out, diags)
}
