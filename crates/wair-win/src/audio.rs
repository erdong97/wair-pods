//! A pair's Windows audio (the helper DLL's `wpn_audio_is_default_output`, `wpn_bt_connect_audio`,
//! `wpn_bt_disconnect_audio` and `wpn_bt_disconnect_handsfree`): whether it is the default output,
//! and the Bluetooth audio driver's one-shot connect and disconnect. A pair's audio endpoints
//! share the container ID of its `BTHENUM\DEV_<address>` devnode.

use std::io;
use std::ptr;

use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_ContainerId, PKEY_Device_FriendlyName};
use windows::Win32::Foundation::ERROR_NOT_FOUND;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AudioSessionStateActive, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    DEVICE_STATE_UNPLUGGED, ERole, IAudioClient, IAudioSessionManager2, IDeviceTopology, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eAll, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSIDENTIFIER, KSIDENTIFIER_0_0, KSPROPERTY_BTAUDIO, KSPROPERTY_ONESHOT_DISCONNECT, KSPROPERTY_ONESHOT_RECONNECT,
    KSPROPERTY_TYPE_GET, KSPROPSETID_BtAudio,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Variant::{VT_CLSID, VT_LPWSTR};
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, PCWSTR};

use crate::{bluetooth, com, wide};

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    com::ensure_mta()?;
    // SAFETY: a plain activation.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// Resolve the current default output each time, including after a Bluetooth handoff.
pub fn master_volume(percent: Option<i32>) -> windows::core::Result<i32> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    let devices = enumerator()?;
    // SAFETY: both interfaces stay alive for these calls. No event context is needed.
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
        if let Some(value) = percent {
            volume.SetMasterVolumeLevelScalar(value.clamp(0, 100) as f32 / 100.0, std::ptr::null())?;
        }
        Ok((volume.GetMasterVolumeLevelScalar()? * 100.0).round() as i32)
    }
}

fn other(e: windows::core::Error) -> io::Error { io::Error::other(e) }

fn container_of(endpoint: &IMMDevice) -> Option<GUID> {
    // SAFETY: COM calls on a live endpoint; the PROPVARIANT is cleared after reading it.
    unsafe {
        let store = endpoint.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_Device_ContainerId).ok()?;
        let inner = &value.Anonymous.Anonymous;
        let id = (inner.vt == VT_CLSID && !inner.Anonymous.puuid.is_null()).then(|| *inner.Anonymous.puuid);
        let _ = PropVariantClear(&mut value);
        id
    }
}

fn same(a: &GUID, b: &windows_sys::core::GUID) -> bool { a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4 }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteIssue { Remote, Missing }

fn remote_name(name: &str) -> bool {
    let s = name.trim().to_ascii_lowercase();
    ["remote audio", "远程音频", "遠端音訊"].iter().any(|n| {
        s == *n || s.ends_with(&format!("({n})")) || s.ends_with(&format!("（{n}）"))
    })
}

/// Read both roles since a player may use a different route from system sounds.
/// Only endpoint IDs go into diagnostics, never user-assigned display names.
pub fn output_route() -> io::Result<(Option<RouteIssue>, String)> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::eMultimedia;
    use windows::Win32::System::Variant::VT_LPWSTR;
    let devices = enumerator().map_err(other)?;
    let mut issue = None;
    let mut ids = String::new();
    for (role, tag) in [(eConsole, "console"), (eMultimedia, "media")] {
        // SAFETY: strings are copied while their COM storage is valid and freed below.
        unsafe {
            let endpoint = match devices.GetDefaultAudioEndpoint(eRender, role) {
                Ok(e) => e,
                Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => {
                    issue.get_or_insert(RouteIssue::Missing);
                    ids.push_str(&format!(" {tag}=none"));
                    continue;
                }
                Err(e) => return Err(other(e)),
            };
            if let Ok(id) = endpoint.GetId() {
                let text = id.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id.0.cast()));
                ids.push_str(&format!(" {tag}={text:?}"));
            }
            if let Ok(mut value) = endpoint.OpenPropertyStore(STGM_READ).and_then(|s| s.GetValue(&PKEY_Device_FriendlyName)) {
                let inner = &value.Anonymous.Anonymous;
                if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null()
                    && inner.Anonymous.pwszVal.to_string().is_ok_and(|n| remote_name(&n)) {
                    issue = Some(RouteIssue::Remote);
                }
                let _ = PropVariantClear(&mut value);
            }
        }
    }
    Ok((issue, ids))
}

#[test]
fn recognize_remote_outputs_without_flagging_local_bluetooth() {
    for name in ["远程音频", "Remote Audio", "Speakers (Remote Audio)", "喇叭（遠端音訊）"] {
        assert!(remote_name(name));
    }
    assert!(!remote_name("Headphones (AirPods Pro)"));
    assert!(!remote_name("Remote Audio Studio"));
}

/// The pair is Windows' default sound output.
pub fn is_default_output(address: u64) -> io::Result<bool> {
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM call on a live enumerator.
    let endpoint = match unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) } {
        Ok(e) => e,
        Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => return Ok(false),
        Err(e) => return Err(other(e)),
    };
    let Some(container) = container_of(&endpoint) else { return Ok(false) };
    Ok(bluetooth::container_id(address).is_some_and(|c| same(&container, &c)))
}

/// Check the default playback endpoint itself, never another device's volume.
pub fn stereo_silent(address: u64) -> io::Result<bool> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    let Some(target) = bluetooth::container_guid(address).filter(|id| *id != GUID::zeroed()) else { return Ok(false) };
    let devices = enumerator().map_err(other)?;
    // SAFETY: both read-only calls use the same live endpoint we checked, even if the default changes.
    unsafe {
        let endpoint = match devices.GetDefaultAudioEndpoint(eRender, eConsole) {
            Ok(e) => e,
            Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => return Ok(false),
            Err(e) => return Err(other(e)),
        };
        if container_of(&endpoint) != Some(target) { return Ok(false); }
        let volume: IAudioEndpointVolume = endpoint.Activate(CLSCTX_ALL, None).map_err(other)?;
        let muted = volume.GetMute();
        if muted.as_ref().is_ok_and(|value| value.as_bool()) { return Ok(true); }
        let level = volume.GetMasterVolumeLevelScalar().map_err(other)?;
        Ok(level == 0.0 || muted.map_err(other)?.as_bool())
    }
}

/// Some app records from one of the pair's active microphone endpoints (its Hands-Free mic): an
/// audio session on it is active. The app's own capture of the virtual mic is not on these.
pub fn hands_free_mic_in_use(address: u64) -> io::Result<bool> { active_session(address, eCapture) }

/// Include playback and capture when deciding whether background recovery can run.
pub fn pair_audio_in_use(address: u64) -> io::Result<bool> { active_session(address, eAll) }

fn active_session(address: u64, flow: windows::Win32::Media::Audio::EDataFlow) -> io::Result<bool> {
    let container = bluetooth::container_id(address).ok_or_else(|| io::Error::other("Bluetooth container unavailable"))?;
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM calls on live objects.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE).map_err(other)?;
        for i in 0..endpoints.GetCount().map_err(other)? {
            let endpoint = endpoints.Item(i).map_err(other)?;
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let manager = endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None).map_err(other)?;
            let sessions = manager.GetSessionEnumerator().map_err(other)?;
            for j in 0..sessions.GetCount().map_err(other)? {
                if sessions.GetSession(j).and_then(|s| s.GetState()).map_err(other)? == AudioSessionStateActive {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Asks Windows to connect the pair's audio (A2DP and Hands-Free): pages it.
pub fn connect(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_RECONNECT, false) }

/// Asks Windows to drop the pair's audio link.
pub fn disconnect(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_DISCONNECT, false) }

/// Drops only the pair's Hands-Free link (A2DP stays): turning Hands-Free off while it is in use
/// would leave the A2DP stream paused for good.
pub fn disconnect_hands_free(address: u64) -> io::Result<()> { one_shot(address, KSPROPERTY_ONESHOT_DISCONNECT, true) }

fn filter_of(endpoint: &IMMDevice) -> Option<String> {
    // SAFETY: the connector's allocated ID is copied before freeing it.
    unsafe {
        let topology = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None).ok()?;
        let id = topology.GetConnector(0).ok()?.GetDeviceIdConnectedTo().ok()?;
        if id.is_null() { return None; }
        let filter = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        filter.filter(|s| !s.is_empty())
    }
}

/// Only an unplugged Audio Sink with an identifiable KS filter is actionable.
/// Active unified render endpoints take precedence over old unplugged entries.
#[derive(Default)]
struct StereoProbe {
    active: bool,
    uncertain: bool,
    unplugged: Option<String>,
}

impl StereoProbe {
    fn observe(&mut self, state: DEVICE_STATE, filter: Option<String>) {
        let Some(filter) = filter else { self.uncertain = true; return };
        let lower = filter.to_ascii_lowercase();
        if lower.contains(r"\\?\bthhfenum") {
            // A call may own this endpoint. Never reconnect over it.
            if state == DEVICE_STATE_ACTIVE { self.uncertain = true; }
        } else if state == DEVICE_STATE_ACTIVE {
            self.active = true;
        } else if state == DEVICE_STATE_UNPLUGGED && lower.contains(r"\\?\bthenum#{0000110b-0000-1000-8000-00805f9b34fb}") {
            if self.unplugged.as_ref().is_some_and(|f| !f.eq_ignore_ascii_case(&filter)) {
                self.uncertain = true;
            }
            self.unplugged = Some(filter);
        } else if state != DEVICE_STATE_UNPLUGGED {
            self.uncertain = true;
        }
    }

    fn status(&self) -> Option<bool> {
        if self.active { Some(true) }
        else if !self.uncertain && self.unplugged.is_some() { Some(false) }
        else { None }
    }
}

fn stereo_probe(devices: &IMMDeviceEnumerator, address: u64) -> windows::core::Result<StereoProbe> {
    let mut probe = StereoProbe::default();
    let Some(target) = bluetooth::container_guid(address).filter(|id| *id != GUID::zeroed()) else { return Ok(probe) };
    // SAFETY: the collection and all queried endpoints stay alive for the duration of the calls.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eRender, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))?;
        for i in 0..endpoints.GetCount()? {
            let endpoint = endpoints.Item(i)?;
            let Some(id) = container_of(&endpoint) else {
                if endpoint.GetState()? == DEVICE_STATE_ACTIVE { probe.uncertain = true; }
                continue;
            };
            if id != target { continue; }
            probe.observe(endpoint.GetState()?, filter_of(&endpoint));
            if probe.active { break; }
        }
    }
    Ok(probe)
}

/// None means no reliable conclusion. Only Some(false) offers an A2DP reconnect.
pub fn stereo_endpoint_active(address: u64) -> io::Result<Option<bool>> {
    let devices = enumerator().map_err(other)?;
    Ok(stereo_probe(&devices, address).map_err(other)?.status())
}

/// Recheck immediately before issuing the request. Do not touch an active
/// endpoint, a capture filter, Hands-Free, volume or the default device.
pub fn reconnect_stereo(address: u64) -> io::Result<()> {
    let devices = enumerator().map_err(other)?;
    let probe = stereo_probe(&devices, address).map_err(other)?;
    match (probe.status(), probe.unplugged) {
        (Some(true), _) => Ok(()),
        (Some(false), Some(filter)) => send_one_shot(&devices, &filter, KSPROPERTY_ONESHOT_RECONNECT).map_err(other),
        _ => Err(io::Error::new(io::ErrorKind::NotFound, "no unambiguous unplugged A2DP endpoint for this pair")),
    }
}

/// The KS filters (BTHENUM = A2DP, BTHHFENUM = Hands-Free) wired to the pair's audio endpoints;
/// only the Hands-Free ones when `hands_free_only`.
fn filters(devices: &IMMDeviceEnumerator, address: u64, hands_free_only: bool) -> windows::core::Result<Vec<String>> {
    let Some(container) = bluetooth::container_id(address) else { return Ok(Vec::new()) };
    let mut filters = Vec::new();
    // SAFETY: COM calls on live objects; the connected-to ID is freed after copying it.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))?;
        for i in 0..endpoints.GetCount()? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let Some(filter) = filter_of(&endpoint) else { continue };
            let lower = filter.to_ascii_lowercase();
            let hands_free = lower.contains(r"\\?\bthhfenum");
            if (hands_free || (!hands_free_only && lower.contains(r"\\?\bthenum"))) && !filters.contains(&filter) {
                filters.push(filter);
            }
        }
    }
    Ok(filters)
}

/// What the check of a pair's speaker endpoint found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderFormat {
    /// No active speaker endpoint of the pair.
    NoEndpoint,
    /// Windows can open the endpoint in its format.
    Ok { rate: u32 },
    /// Issue #29: the endpoint's stored format does not match the link, so nothing plays.
    /// `link_rates` are the rates the endpoint takes in exclusive mode instead.
    Mismatch { rate: u32, link_rates: Vec<u32> },
}

/// Opens the pair's active speaker endpoint in shared mode, as any player would, without
/// playing. When that fails with AUDCLNT_E_UNSUPPORTED_FORMAT the endpoint's stored format
/// (Sound settings > device > format) differs from the A2DP link's: the rates the endpoint takes
/// are probed, to log what would repair it.
pub fn check_render_format(address: u64) -> io::Result<RenderFormat> {
    let Some(container) = bluetooth::container_id(address) else { return Ok(RenderFormat::NoEndpoint) };
    let devices = enumerator().map_err(other)?;
    // SAFETY: COM calls on live objects; the mix format is freed after use.
    unsafe {
        let endpoints = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(other)?;
        for i in 0..endpoints.GetCount().map_err(other)? {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            if !container_of(&endpoint).is_some_and(|c| same(&c, &container)) {
                continue;
            }
            let client = endpoint.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(other)?;
            let mix = client.GetMixFormat().map_err(other)?;
            let format = *mix;
            // 1 s of buffer; the client is released unstarted.
            let opened = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, mix, None);
            CoTaskMemFree(Some(mix.cast()));
            return Ok(match opened {
                Ok(()) => RenderFormat::Ok { rate: format.nSamplesPerSec },
                Err(e) if e.code() == AUDCLNT_E_UNSUPPORTED_FORMAT => {
                    let link_rates = [44_100u32, 48_000]
                        .into_iter()
                        .filter(|&rate| rate != format.nSamplesPerSec && takes_pcm(&endpoint, rate))
                        .collect();
                    RenderFormat::Mismatch { rate: format.nSamplesPerSec, link_rates }
                }
                Err(e) => return Err(other(e)),
            });
        }
    }
    Ok(RenderFormat::NoEndpoint)
}

/// The endpoint takes 16-bit stereo PCM at `rate` in exclusive mode.
fn takes_pcm(endpoint: &IMMDevice, rate: u32) -> bool {
    let format = WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: 2,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    // SAFETY: a fresh client per probe; the format outlives the call.
    unsafe {
        endpoint
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .map(|c| c.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &format, None) == windows::Win32::Foundation::S_OK)
            .unwrap_or(false)
    }
}

fn send_one_shot(devices: &IMMDeviceEnumerator, filter: &str, property: KSPROPERTY_BTAUDIO) -> windows::core::Result<()> {
    let id = wide(filter);
    let mut request = KSIDENTIFIER::default();
    request.Anonymous.Anonymous = KSIDENTIFIER_0_0 { Set: KSPROPSETID_BtAudio, Id: property.0 as u32, Flags: KSPROPERTY_TYPE_GET };
    let mut returned = 0u32;
    // SAFETY: the ID is NUL-terminated; the request is a whole KSPROPERTY with no data.
    unsafe {
        devices.GetDevice(PCWSTR(id.as_ptr())).and_then(|d| d.Activate::<IKsControl>(CLSCTX_ALL, None)).and_then(|c| {
            c.KsProperty(&request, size_of::<KSIDENTIFIER>() as u32, ptr::null_mut(), 0, &mut returned)
        })
    }
}

fn one_shot(address: u64, property: KSPROPERTY_BTAUDIO, hands_free_only: bool) -> io::Result<()> {
    let devices = enumerator().map_err(other)?;
    let filters = filters(&devices, address, hands_free_only).map_err(other)?;
    if filters.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no Bluetooth audio endpoint for the pair"));
    }
    let mut failure = None;
    let mut issued = false;
    for filter in filters {
        let r = send_one_shot(&devices, &filter, property);
        match r {
            Ok(()) => issued = true,
            Err(e) => failure = Some(e),
        }
    }
    match (issued, failure) {
        (true, _) | (false, None) => Ok(()),
        (false, Some(e)) => Err(other(e)),
    }
}

// ---- default microphone switching ------------------------------------------------------------
//
// Windows has no public API to set the default endpoint; the Sound settings page uses the
// undocumented IPolicyConfig. Only SetDefaultEndpoint is called; the ten methods before it are
// declared (never called) to keep the vtable layout.

/// CLSID_CPolicyConfigClient.
const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

#[allow(non_snake_case)]
mod policy_config {
    use super::*;

    #[windows::core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: IUnknown {
        pub fn GetMixFormat(&self, device_id: PCWSTR, format: *mut *mut WAVEFORMATEX) -> HRESULT;
        pub fn GetDeviceFormat(&self, device_id: PCWSTR, default: i32, format: *mut *mut WAVEFORMATEX) -> HRESULT;
        pub fn ResetDeviceFormat(&self, device_id: PCWSTR) -> HRESULT;
        pub fn SetDeviceFormat(&self, device_id: PCWSTR, endpoint_format: *mut WAVEFORMATEX, mix_format: *mut WAVEFORMATEX) -> HRESULT;
        pub fn GetProcessingPeriod(&self, device_id: PCWSTR, default: i32, default_period: *mut i64, minimum_period: *mut i64) -> HRESULT;
        pub fn SetProcessingPeriod(&self, device_id: PCWSTR, period: *mut i64) -> HRESULT;
        pub fn GetShareMode(&self, device_id: PCWSTR, mode: *mut u32) -> HRESULT;
        pub fn SetShareMode(&self, device_id: PCWSTR, mode: *mut u32) -> HRESULT;
        pub fn GetPropertyValue(&self, device_id: PCWSTR, key: *const core::ffi::c_void, value: *mut core::ffi::c_void) -> HRESULT;
        pub fn SetPropertyValue(&self, device_id: PCWSTR, key: *const core::ffi::c_void, value: *mut core::ffi::c_void) -> HRESULT;
        pub fn SetDefaultEndpoint(&self, device_id: PCWSTR, role: ERole) -> HRESULT;
        pub fn SetEndpointVisibility(&self, device_id: PCWSTR, visible: i32) -> HRESULT;
    }
}
use policy_config::IPolicyConfig;

/// The WPods virtual mic's KS filter path, lowercase (the service's USB mic device).
const OWN_MIC_FILTER: &str = r"\\?\usb#vid_1209&pid_0001";

/// A default-microphone switch to undo on disconnect: the defaults from before it.
#[derive(Clone, Debug)]
pub struct MicSwitch {
    address: u64,
    /// The endpoint switched to, and its friendly name (for the log).
    pub target_id: String,
    pub target_name: String,
    previous_console: Option<String>,
    previous_communications: Option<String>,
}

fn endpoint_id(endpoint: &IMMDevice) -> Option<String> {
    // SAFETY: COM call on a live endpoint; the ID is freed after copying it.
    unsafe {
        let id = endpoint.GetId().ok()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0.cast()));
        (!text.is_empty()).then_some(text)
    }
}

fn friendly_name(endpoint: &IMMDevice) -> String {
    // SAFETY: COM calls on a live endpoint; the PROPVARIANT is cleared after reading it.
    unsafe {
        let Ok(store) = endpoint.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(mut value) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let inner = &value.Anonymous.Anonymous;
        let name = if inner.vt == VT_LPWSTR { inner.Anonymous.pwszVal.to_string().unwrap_or_default() } else { String::new() };
        let _ = PropVariantClear(&mut value);
        name
    }
}

/// The endpoint's KS filter (its device interface path, lowercase), or empty when it has none.
fn mic_filter_of(endpoint: &IMMDevice) -> String {
    // SAFETY: COM calls on live objects; the connected-to ID is freed after copying it.
    unsafe {
        let Ok(topology) = endpoint.Activate::<IDeviceTopology>(CLSCTX_ALL, None) else { return String::new() };
        let Ok(connector) = topology.GetConnector(0) else { return String::new() };
        let Ok(id) = connector.GetDeviceIdConnectedTo() else { return String::new() };
        let filter = id.to_string().unwrap_or_default().to_ascii_lowercase();
        CoTaskMemFree(Some(id.0.cast()));
        filter
    }
}

/// The active capture endpoints as (id, name, is the virtual mic, is the pair's Hands-Free mic).
fn capture_endpoints(devices: &IMMDeviceEnumerator, address: u64) -> Vec<(String, String, bool, bool)> {
    let container = bluetooth::container_id(address);
    let mut found = Vec::new();
    // SAFETY: COM calls on live objects.
    unsafe {
        let Ok(endpoints) = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else { return found };
        for i in 0..endpoints.GetCount().unwrap_or(0) {
            let Ok(endpoint) = endpoints.Item(i) else { continue };
            let Some(id) = endpoint_id(&endpoint) else { continue };
            let filter = mic_filter_of(&endpoint);
            let own = filter.contains(OWN_MIC_FILTER);
            let hands_free = container.is_some_and(|c| container_of(&endpoint).is_some_and(|e| same(&e, &c)))
                && filter.contains(r"\\?\bthhfenum");
            found.push((id, friendly_name(&endpoint), own, hands_free));
        }
    }
    found
}

fn default_capture_id(devices: &IMMDeviceEnumerator, role: ERole) -> Option<String> {
    // SAFETY: COM call on a live enumerator.
    unsafe { devices.GetDefaultAudioEndpoint(eCapture, role).ok().and_then(|e| endpoint_id(&e)) }
}

fn set_default_endpoint(id: &str, role: ERole) -> io::Result<()> {
    com::ensure_mta().map_err(other)?;
    let wide_id = wide(id);
    // SAFETY: plain activation of the policy config client; the ID is NUL-terminated and
    // outlives the call.
    unsafe {
        let policy: IPolicyConfig = CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL).map_err(other)?;
        policy.SetDefaultEndpoint(PCWSTR(wide_id.as_ptr()), role).ok().map_err(other)
    }
}

/// Makes the pair's microphone Windows' default recording and communications device, remembering
/// the defaults from before. `prefer_virtual`: the mic comes through wair-pods (stereo stream or
/// HD voice), so the virtual mic is the pair's mic; else its Hands-Free mic is. The other is the
/// fallback either way. The endpoint can take a moment to appear after the link comes up, so
/// this polls for a few seconds; `Ok(None)` when no matching endpoint shows up (nothing changed).
pub fn switch_default_mic(address: u64, prefer_virtual: bool) -> io::Result<Option<MicSwitch>> {
    let devices = enumerator().map_err(other)?;
    let mut target = None;
    for attempt in 0..12 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let endpoints = capture_endpoints(&devices, address);
        let pick = |own: bool| endpoints.iter().find(|(_, _, o, h)| if own { *o } else { *h }).cloned();
        target = pick(prefer_virtual).or_else(|| pick(!prefer_virtual));
        if target.is_some() {
            break;
        }
    }
    let Some((target_id, target_name, _, _)) = target else {
        log::warn!("mic switch: no microphone endpoint for the pair, default left alone");
        return Ok(None);
    };
    let switch = MicSwitch {
        address,
        previous_console: default_capture_id(&devices, eConsole),
        previous_communications: default_capture_id(&devices, eCommunications),
        target_id,
        target_name,
    };
    set_default_endpoint(&switch.target_id, eConsole)?;
    set_default_endpoint(&switch.target_id, eCommunications)?;
    log::info!("mic switch: default microphone is now {} ({})", switch.target_name, switch.target_id);
    Ok(Some(switch))
}

/// Undoes [`switch_default_mic`]: back to the defaults from before it, or to another active
/// microphone (not the pair's, not the virtual mic) when those are gone.
pub fn restore_default_mic(switch: &MicSwitch) -> io::Result<()> {
    let devices = enumerator().map_err(other)?;
    let endpoints = capture_endpoints(&devices, switch.address);
    let usable = |id: &str| endpoints.iter().any(|(e, _, _, _)| e == id);
    let fallback = endpoints
        .iter()
        .find(|(id, _, own, hands_free)| id != &switch.target_id && !own && !hands_free)
        .map(|(id, name, _, _)| (id.clone(), name.clone()));
    for (role, previous) in [(eConsole, &switch.previous_console), (eCommunications, &switch.previous_communications)] {
        let restore = previous
            .as_deref()
            .filter(|id| *id != switch.target_id && usable(id))
            .map(str::to_string)
            .or_else(|| fallback.as_ref().map(|(id, _)| id.clone()));
        match restore {
            Some(id) => {
                set_default_endpoint(&id, role)?;
                log::info!("mic switch: default microphone restored to {id}");
            }
            None => log::warn!("mic switch: no other microphone to restore to, default left as is"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINK: &str = r"\\?\BTHENUM#{0000110B-0000-1000-8000-00805F9B34FB}_VID&0001004c#1";
    const HF: &str = r"\\?\BTHHFENUM#BthHFPAudio#1";

    #[test]
    fn only_a_known_unplugged_audio_sink_can_request_reconnect() {
        let mut probe = StereoProbe::default();
        assert_eq!(probe.status(), None);
        for filter in [HF, r"\\?\BTHENUM#{0000110a-0000-1000-8000-00805f9b34fb}", r"\\?\USB#1"] {
            probe.observe(DEVICE_STATE_UNPLUGGED, Some(filter.into()));
            assert_eq!(probe.status(), None);
        }
        probe.observe(DEVICE_STATE_UNPLUGGED, Some(SINK.into()));
        probe.observe(DEVICE_STATE_UNPLUGGED, Some(SINK.to_ascii_lowercase()));
        assert_eq!(probe.status(), Some(false));
        probe.observe(DEVICE_STATE_UNPLUGGED, Some(format!("{SINK}2")));
        assert_eq!(probe.status(), None);
    }

    #[test]
    fn an_active_render_endpoint_wins_even_with_a_unified_filter() {
        for filter in [SINK, r"\\?\SWD#MMDEVAPI#Unified"] {
            let mut probe = StereoProbe::default();
            probe.observe(DEVICE_STATE_UNPLUGGED, Some(SINK.into()));
            probe.observe(DEVICE_STATE_ACTIVE, Some(filter.into()));
            assert_eq!(probe.status(), Some(true));
        }
    }

    #[test]
    fn hands_free_or_unreadable_active_endpoint_blocks_a_reconnect() {
        for filter in [Some(HF.into()), None] {
            let mut probe = StereoProbe::default();
            probe.observe(DEVICE_STATE_ACTIVE, filter);
            probe.observe(DEVICE_STATE_UNPLUGGED, Some(SINK.into()));
            assert_eq!(probe.status(), None);
        }
    }

    /// Reads only: the default output and the pair's audio filters.
    /// `WAIR_AAP_ADDRESS=AABBCCDDEEFF cargo test -p wair-win live_audio -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a paired pair"]
    fn live_audio_reads_the_pairs_endpoints() {
        let address = u64::from_str_radix(&std::env::var("WAIR_AAP_ADDRESS").expect("WAIR_AAP_ADDRESS"), 16).unwrap();
        println!("container: {:?}", bluetooth::container_id(address).map(|g| g.data1));
        println!("default output: {:?}", is_default_output(address));
        println!("filters: {:?}", filters(&enumerator().unwrap(), address, false));
        println!("render format: {:?}", check_render_format(address));
        println!("hands-free mic in use: {:?}", hands_free_mic_in_use(address));
    }
}
