//! Multi-device Bluetooth audio input (A2DP Sink) via Windows' `AudioPlaybackConnection`.
//! Paired phones and tablets (iPhone, Android, iPad, etc.) stream into Windows' audio mixer and
//! play out through the current default output (AirPods) together with PC audio.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use wair_win::audio_sink::{self, SinkStatus};

use super::{Core, get, lock};

pub use wair_win::audio_sink::SinkStatus as AudioSourceStatus;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UXPLAY_URL: &str =
    "https://github.com/leapbtw/uxplay-windows/releases/download/2.0.0.1736/uxplay-windows.zip";
const UXPLAY_SHA256: &str =
    "9d3a51c15fc9db857351195e7eb7bbb21700d9ae25d936a54bcf8536b62cca18";
const UXPLAY_ARGS: &str = "-n wair-pods -nh -vs 0";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AirPlayState {
    #[default]
    Missing,
    Downloading,
    DownloadFailed,
    Stopped,
    Running,
}

static AIRPLAY_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
static AIRPLAY_DL: OnceLock<Mutex<Option<AirPlayState>>> = OnceLock::new();

fn airplay_slot() -> &'static Mutex<Option<Child>> { AIRPLAY_CHILD.get_or_init(|| Mutex::new(None)) }
fn dl_slot() -> &'static Mutex<Option<AirPlayState>> { AIRPLAY_DL.get_or_init(|| Mutex::new(None)) }

fn managed_uxplay_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("WPods").join("uxplay"))
}

fn find_uxplay() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let p = dir.join("uxplay").join("uxplay-windows.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(dir) = managed_uxplay_dir() {
        let p = dir.join("uxplay-windows.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    let tools = PathBuf::from(r"D:\P\Tools\uxplay\uxplay-windows.exe");
    if tools.is_file() {
        return Some(tools);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("uxplay-windows.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn airplay_state() -> AirPlayState {
    let mut slot = lock(airplay_slot());
    if let Some(child) = slot.as_mut() {
        match child.try_wait() {
            Ok(None) => return AirPlayState::Running,
            _ => *slot = None,
        }
    }
    drop(slot);
    if find_uxplay().is_some() {
        return AirPlayState::Stopped;
    }
    lock(dl_slot()).unwrap_or(AirPlayState::Missing)
}

fn verify_sha256(file: &Path, expected: &str) -> bool {
    let Ok(out) = Command::new("certutil")
        .args(["-hashfile"])
        .arg(file)
        .arg("SHA256")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let expected = expected.trim().to_ascii_lowercase();
    text.lines().any(|line| {
        let clean: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        clean.eq_ignore_ascii_case(&expected)
    })
}

fn install_uxplay() -> Result<PathBuf, String> {
    let dir = managed_uxplay_dir().ok_or_else(|| "LOCALAPPDATA is not set".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create dir failed: {e}"))?;
    let zip = dir.join("uxplay-windows.zip.part");
    let _ = std::fs::remove_file(&zip);

    let dl = Command::new("curl.exe")
        .args(["-fsSL", "--retry", "2", "--connect-timeout", "15", "-o"])
        .arg(&zip)
        .arg(UXPLAY_URL)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !dl.success() {
        let _ = std::fs::remove_file(&zip);
        return Err(format!("download exited with {dl}"));
    }

    if !verify_sha256(&zip, UXPLAY_SHA256) {
        let _ = std::fs::remove_file(&zip);
        return Err("SHA-256 verification failed".to_string());
    }

    let extract = Command::new("tar.exe")
        .args(["-xf"])
        .arg(&zip)
        .arg("-C")
        .arg(&dir)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("tar failed: {e}"))?;
    let _ = std::fs::remove_file(&zip);
    if !extract.success() {
        return Err(format!("extract exited with {extract}"));
    }

    let exe = dir.join("uxplay-windows.exe");
    if !exe.is_file() {
        return Err("uxplay-windows.exe missing after extract".to_string());
    }
    Ok(exe)
}

fn write_audio_only_args() {
    if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
        let cfg_dir = appdata.join("leapbtw").join("uxplay-windows");
        if std::fs::create_dir_all(&cfg_dir).is_ok() {
            let _ = std::fs::write(cfg_dir.join("arguments.txt"), UXPLAY_ARGS);
        }
    }
}

/// Estimated Bluetooth radio airtime weights (100 = comfortable single-adapter ceiling).
/// Calibrated so one A2DP Sink source plus AirPods output already exceeds 100% on a single PC adapter.
pub const LOAD_CAPACITY: u32 = 100;
pub const LOAD_PERIPHERALS: u32 = 10;
pub const LOAD_AIRPODS_OUT: u32 = 40;
pub const LOAD_MIC_UP: u32 = 25;
pub const LOAD_A2DP_SOURCE: u32 = 55;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadBand {
    Ok,
    High,
    Overloaded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadKind {
    Output,
    Mic,
    Source,
    Peripherals,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadSegment {
    pub kind: LoadKind,
    pub label: String,
    pub units: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BluetoothLoad {
    pub total: u32,
    pub band: LoadBand,
    pub segments: Vec<LoadSegment>,
}

impl BluetoothLoad {
    /// Estimates concurrent 2.4 GHz Bluetooth load across AirPods output, optional mic uplink,
    /// active/connecting A2DP Sink sources, and a small baseline for BLE peripherals.
    pub fn estimate(
        airpods_connected: bool,
        mic_active: bool,
        sources: &[AudioSourceItem],
    ) -> Self {
        let mut segments = Vec::new();
        if airpods_connected {
            segments.push(LoadSegment { kind: LoadKind::Output, label: String::new(), units: LOAD_AIRPODS_OUT });
        }
        if mic_active {
            segments.push(LoadSegment { kind: LoadKind::Mic, label: String::new(), units: LOAD_MIC_UP });
        }
        for s in sources {
            if matches!(s.status, SinkStatus::Connected | SinkStatus::Connecting) {
                segments.push(LoadSegment { kind: LoadKind::Source, label: s.name.clone(), units: LOAD_A2DP_SOURCE });
            }
        }
        segments.push(LoadSegment { kind: LoadKind::Peripherals, label: String::new(), units: LOAD_PERIPHERALS });
        let total: u32 = segments.iter().map(|s| s.units).sum();
        let band = if total > LOAD_CAPACITY {
            LoadBand::Overloaded
        } else if total >= 80 {
            LoadBand::High
        } else {
            LoadBand::Ok
        };
        Self { total, band, segments }
    }

    /// Projected load if one more A2DP Sink source connects.
    pub fn after_adding_source(&self) -> u32 { self.total + LOAD_A2DP_SOURCE }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSourceItem {
    pub id: String,
    pub name: String,
    pub status: SinkStatus,
}

#[derive(Clone, Debug, Default)]
pub struct AudioSourcesView {
    pub loading: bool,
    pub error: bool,
    pub airplay: AirPlayState,
    pub devices: Vec<AudioSourceItem>,
}

impl Core {
    pub(super) fn init_audio_sources(self: &Arc<Self>) {
        audio_sink::set_on_change(|| {
            if let Some(core) = get() {
                core.refresh_audio_sources();
            }
        });
        // Warm up the optional AirPlay receiver in the background after startup so it is ready on click.
        if find_uxplay().is_none() {
            let core = self.clone();
            let _ = thread::Builder::new().name("airplay-prefetch".into()).spawn(move || {
                thread::sleep(Duration::from_secs(8));
                if find_uxplay().is_none() {
                    core.download_airplay();
                }
            });
        }
    }

    pub fn download_airplay(self: &Arc<Self>) {
        if find_uxplay().is_some() {
            *lock(dl_slot()) = None;
            lock(&self.audio_sources).airplay = AirPlayState::Stopped;
            self.mark();
            return;
        }
        {
            let mut dl = lock(dl_slot());
            if *dl == Some(AirPlayState::Downloading) {
                return;
            }
            *dl = Some(AirPlayState::Downloading);
        }
        lock(&self.audio_sources).airplay = AirPlayState::Downloading;
        self.mark();
        let core = self.clone();
        let _ = thread::Builder::new().name("airplay-download".into()).spawn(move || {
            match install_uxplay() {
                Ok(exe) => {
                    log::info!("airplay: installed to {}", exe.display());
                    write_audio_only_args();
                    *lock(dl_slot()) = None;
                    lock(&core.audio_sources).airplay = AirPlayState::Stopped;
                }
                Err(e) => {
                    log::warn!("airplay: background download failed: {e}");
                    *lock(dl_slot()) = Some(AirPlayState::DownloadFailed);
                    lock(&core.audio_sources).airplay = AirPlayState::DownloadFailed;
                }
            }
            core.mark();
        });
    }

    pub fn refresh_audio_sources(self: &Arc<Self>) {
        {
            let mut state = lock(&self.audio_sources);
            if state.loading {
                return;
            }
            state.loading = true;
            state.error = false;
        }
        self.mark();
        let core = self.clone();
        let _ = thread::Builder::new().name("audio-sources".into()).spawn(move || {
            match audio_sink::list_sources() {
                Ok(list) => {
                    let mut state = lock(&core.audio_sources);
                    state.loading = false;
                    state.error = false;
                    state.devices = list
                        .into_iter()
                        .map(|d| AudioSourceItem { id: d.id, name: d.name, status: d.status })
                        .collect();
                }
                Err(e) => {
                    log::warn!("audio sources: list failed: {e}");
                    let mut state = lock(&core.audio_sources);
                    state.loading = false;
                    state.error = true;
                }
            }
            core.mark();
        });
    }

    pub fn connect_audio_source(self: &Arc<Self>, id: String) {
        {
            let mut state = lock(&self.audio_sources);
            if let Some(item) = state.devices.iter_mut().find(|d| d.id == id) {
                if item.status == SinkStatus::Connecting {
                    return;
                }
                item.status = SinkStatus::Connecting;
            }
        }
        self.mark();
        let core = self.clone();
        let _ = thread::Builder::new().name("audio-source-open".into()).spawn(move || {
            let status = match audio_sink::connect(&id) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("audio sources: connect failed for {id}: {e}");
                    SinkStatus::Failed
                }
            };
            {
                let mut state = lock(&core.audio_sources);
                if let Some(item) = state.devices.iter_mut().find(|d| d.id == id) {
                    item.status = status;
                }
            }
            core.mark();
        });
    }

    pub fn disconnect_audio_source(self: &Arc<Self>, id: String) {
        {
            let mut state = lock(&self.audio_sources);
            if let Some(item) = state.devices.iter_mut().find(|d| d.id == id) {
                item.status = SinkStatus::Disconnected;
            }
        }
        self.mark();
        let core = self.clone();
        let _ = thread::Builder::new().name("audio-source-close".into()).spawn(move || {
            audio_sink::disconnect(&id);
            core.mark();
        });
    }

    pub fn connect_all_audio_sources(self: &Arc<Self>) {
        let ids: Vec<String> = lock(&self.audio_sources)
            .devices
            .iter()
            .filter(|d| !matches!(d.status, SinkStatus::Connected | SinkStatus::Connecting))
            .map(|d| d.id.clone())
            .collect();
        for id in ids {
            self.connect_audio_source(id);
        }
    }

    pub fn disconnect_all_audio_sources(self: &Arc<Self>) {
        {
            let mut state = lock(&self.audio_sources);
            for d in &mut state.devices {
                d.status = SinkStatus::Disconnected;
            }
        }
        self.mark();
        let core = self.clone();
        let _ = thread::Builder::new().name("audio-source-close-all".into()).spawn(move || {
            audio_sink::disconnect_all();
            core.mark();
        });
    }

    pub fn start_airplay(&self) {
        let Some(path) = find_uxplay() else {
            lock(&self.audio_sources).airplay = AirPlayState::Missing;
            self.mark();
            return;
        };
        let mut slot = lock(airplay_slot());
        if let Some(child) = slot.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return;
        }
        let mut cmd = Command::new(&path);
        if let Some(dir) = path.parent() {
            cmd.current_dir(dir);
        }
        // Configure uxplay-windows for audio-only (no video mirroring, saves Wi-Fi bandwidth).
        write_audio_only_args();
        match cmd.spawn() {
            Ok(child) => {
                *slot = Some(child);
                lock(&self.audio_sources).airplay = AirPlayState::Running;
            }
            Err(e) => {
                log::warn!("airplay: failed to start {}: {e}", path.display());
                *slot = None;
                lock(&self.audio_sources).airplay = AirPlayState::Stopped;
            }
        }
        drop(slot);
        self.mark();
    }

    pub fn stop_airplay(&self) {
        let mut slot = lock(airplay_slot());
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(slot);
        lock(&self.audio_sources).airplay = if find_uxplay().is_some() { AirPlayState::Stopped } else { AirPlayState::Missing };
        self.mark();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(name: &str, status: SinkStatus) -> AudioSourceItem {
        AudioSourceItem { id: name.to_string(), name: name.to_string(), status }
    }

    #[test]
    fn bluetooth_load_budget_flags_concurrent_a2dp_overload() {
        let none = BluetoothLoad::estimate(true, false, &[]);
        assert_eq!(none.total, 50);
        assert_eq!(none.band, LoadBand::Ok);

        let with_mic = BluetoothLoad::estimate(true, true, &[]);
        assert_eq!(with_mic.total, 75);
        assert_eq!(with_mic.band, LoadBand::Ok);

        let one = BluetoothLoad::estimate(true, false, &[src("iPhone", SinkStatus::Connected)]);
        assert_eq!(one.total, 105);
        assert_eq!(one.band, LoadBand::Overloaded);

        let two = BluetoothLoad::estimate(
            true,
            false,
            &[src("iPhone", SinkStatus::Connected), src("SU", SinkStatus::Connected)],
        );
        assert_eq!(two.total, 160);
        assert_eq!(two.band, LoadBand::Overloaded);
        assert_eq!(one.after_adding_source(), 160);
    }
}
