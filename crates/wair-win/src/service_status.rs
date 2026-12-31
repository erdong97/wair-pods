//! The service's state over its status pipe (`WPods.Service`), as the C# `ServiceStatus` tracks it:
//! one connection, reopened with a capped backoff (1 s doubling up to 8 s) whenever it closes.
//!
//! The service sends its state and its update state after every connect and on every change. The
//! app replays HD voice choices on each connect and only sends explicit update commands.
//! A command sent while the pipe is closed is logged and
//! dropped.
//!
//! Only a live service can confirm Native mode. A persisted Guard flag alone cannot accept Retry.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use wair_ipc::status::{FromService, ServiceState, ToService};
pub use wair_ipc::status::{Advert, UpdateInfo, UpdateStatus};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
use windows::core::{PCWSTR, w};

use crate::pipe::Pipe;

/// Keep discovery responsive after an install or a late service start.
const MAX_BACKOFF_SHIFT: u32 = 3;
/// A command waits at most this long for the pipe to take it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// The service's state as the app sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Taking over the adapter.
    Starting,
    /// The adapter runs through the service; every feature works.
    Running,
    /// The Guard gave the adapter back to Windows' own driver after repeated failures (B2).
    Native,
    /// No adapter to take over; the detail says why: "not-usb" (B3), "none", "usbip-missing".
    Unsupported,
    /// An update is installing: the app closes and the new service reopens it.
    Updating,
    /// App side only: the status pipe is unavailable.
    NotRunning,
}

impl From<ServiceState> for State {
    fn from(s: ServiceState) -> Self {
        match s {
            ServiceState::Starting => Self::Starting,
            ServiceState::Running => Self::Running,
            ServiceState::Native => Self::Native,
            ServiceState::Unsupported => Self::Unsupported,
            ServiceState::Updating => Self::Updating,
        }
    }
}

/// A change, reported on the client's own thread in the order it happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    State { state: State, detail: String },
    Update(UpdateInfo),
    /// An AirPods proximity advert the service heard (Windows' own watcher may hear none).
    Advert(Advert),
}

/// What is known before the service said anything (`UpdateInfo.Unknown`): unattended updates are disabled.
pub fn unknown_update() -> UpdateInfo {
    UpdateInfo {
        status: UpdateStatus::Idle,
        progress: None,
        auto: false,
        checked: false,
        installed: String::new(),
        available: String::new(),
        notes_url: String::new(),
        error: String::new(),
    }
}

type Connect = Box<dyn Fn() -> io::Result<Pipe> + Send>;
type OnChange = Box<dyn Fn(Change) + Send>;

struct Shared {
    pipe: Option<Arc<Pipe>>,
    state: Option<State>,
    detail: String,
    update: UpdateInfo,
    /// HD voice per pair as last set; sent again after every connect.
    hd_voice: BTreeMap<u64, bool>,
    failures: u32,
    retry_sent: bool,
    reconnect: bool,
    stopped: bool,
}

struct Inner {
    shared: Mutex<Shared>,
    /// Wakes the backoff wait when the client stops.
    wake: Condvar,
}

fn lock(m: &Mutex<Shared>) -> MutexGuard<'_, Shared> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The client; cheap to clone.
#[derive(Clone)]
pub struct ServiceStatus {
    inner: Arc<Inner>,
}

impl ServiceStatus {
    /// Starts the client on a thread of its own. `on_change` runs on that thread, outside the
    /// client's lock, so it may call back in.
    pub fn start(on_change: impl Fn(Change) + Send + 'static) -> Self {
        Self::start_with(Box::new(|| Pipe::connect(wair_ipc::STATUS_PIPE, wair_ipc::SERVICE_NAME)), Box::new(on_change))
    }

    fn start_with(connect: Connect, on_change: OnChange) -> Self {
        let inner = Arc::new(Inner {
            shared: Mutex::new(Shared {
                pipe: None,
                state: None,
                detail: String::new(),
                update: unknown_update(),
                hd_voice: BTreeMap::new(),
                failures: 0,
                retry_sent: false,
                reconnect: false,
                stopped: false,
            }),
            wake: Condvar::new(),
        });
        let client = Self { inner };
        let run = client.clone();
        let spawned = thread::Builder::new().name("service-status".into()).spawn(move || run.run(&*connect, &*on_change));
        if let Err(e) = spawned {
            log::error!("service: status thread not started: {e}");
        }
        client
    }

    /// The last state (`None` before the first connect attempt) and its detail.
    pub fn state(&self) -> (Option<State>, String) {
        let s = lock(&self.inner.shared);
        (s.state, s.detail.clone())
    }

    /// The last update state.
    pub fn update(&self) -> UpdateInfo { lock(&self.inner.shared).update.clone() }

    /// Wake a pending retry without touching Bluetooth or trusting another pipe server.
    pub fn reconnect(&self) {
        let mut s = lock(&self.inner.shared);
        if s.state != Some(State::NotRunning) || s.stopped { return; }
        s.failures = 0;
        s.reconnect = true;
        self.inner.wake.notify_all();
    }

    /// Asks the service to take over the adapter again.
    pub fn retry(&self) -> bool {
        let mut s = lock(&self.inner.shared);
        if s.stopped || s.state != Some(State::Native) || s.retry_sent { return false; }
        s.retry_sent = send_locked(&s, &ToService::Retry, "retry adapter takeover (Native)");
        s.retry_sent
    }

    pub fn check_update(&self) { self.send(&ToService::CheckUpdate, "check for updates") }

    pub fn update_now(&self) { self.send(&ToService::DownloadUpdate, "download update") }
    pub fn cancel_download(&self) { self.send(&ToService::CancelDownload, "cancel download") }
    pub fn install_update(&self) { self.send(&ToService::InstallUpdate, "install update") }

    /// Tells the service to run Hands-Free itself for the pair (HD voice on) or not; it keeps the
    /// choice until it restarts, and the client repeats it after every connect.
    pub fn set_hd_voice(&self, address: u64, on: bool) {
        // Under the lock, so a reconnect's replay never sends an older choice after this one.
        let mut s = lock(&self.inner.shared);
        s.hd_voice.insert(address, on);
        send_locked(&s, &ToService::SetHdVoice { address, on }, &hd_voice_what(address, on));
    }

    /// Closes the pipe and ends the thread; later commands are dropped.
    pub fn stop(&self) {
        let mut s = lock(&self.inner.shared);
        s.stopped = true;
        if let Some(pipe) = s.pipe.take() {
            pipe.cancel();
        }
        self.inner.wake.notify_all();
    }

    fn send(&self, message: &ToService, what: &str) { send_locked(&lock(&self.inner.shared), message, what); }

    fn run(&self, connect: &dyn Fn() -> io::Result<Pipe>, on_change: &dyn Fn(Change)) {
        loop {
            let opened = connect();
            let detail = opened.as_ref().err().map(|e| diagnose(e.raw_os_error()));
            let mut s = lock(&self.inner.shared);
            if s.stopped {
                return;
            }
            let pipe = match opened {
                Ok(pipe) => Arc::new(pipe),
                Err(e) => {
                    log::warn!("service: pipe open failed: {e}");
                    let change = set_state(&mut s, State::NotRunning, detail.unwrap_or_default());
                    let delay = schedule(&mut s);
                    drop(s);
                    if let Some(c) = change {
                        on_change(c);
                    }
                    if !self.wait(delay) {
                        return;
                    }
                    continue;
                }
            };
            log::info!("service: pipe opened");
            s.reconnect = false;
            s.pipe = Some(pipe.clone());
            // Legacy services interpret AppStarted as permission to install.
            for (&address, &on) in &s.hd_voice {
                send_locked(&s, &ToService::SetHdVoice { address, on }, &hd_voice_what(address, on));
            }
            drop(s);
            let reason = self.read_loop(&pipe, on_change);
            let mut s = lock(&self.inner.shared);
            if s.stopped {
                return;
            }
            log::warn!("service: {reason}; reconnecting");
            s.pipe = None;
            let detail = if reason == "no initial service state" { "timeout".into() } else { String::new() };
            let change = set_state(&mut s, State::NotRunning, detail);
            let delay = schedule(&mut s);
            drop(s);
            if let Some(c) = change { on_change(c); }
            if !self.wait(delay) {
                return;
            }
        }
    }

    /// Reads until the pipe fails; returns why.
    fn read_loop(&self, pipe: &Pipe, on_change: &dyn Fn(Change)) -> String {
        // A connected but silent pipe must not block the first state forever.
        // Once the initial state arrives the service can legitimately stay quiet.
        let mut deadline = Some(std::time::Instant::now() + Duration::from_secs(8));
        loop {
            let timeout = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
            if timeout == Some(Duration::ZERO) { return "no initial service state".into(); }
            let message = match pipe.read(timeout) {
                Ok(Some(m)) => m,
                Ok(None) => return "no initial service state".into(),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return "pipe closed by the service".into(),
                Err(e) => return format!("read failed: {e}"),
            };
            let change = match FromService::decode(&message) {
                Ok(FromService::State { state, detail }) => {
                    let mut s = lock(&self.inner.shared);
                    deadline = None;
                    s.failures = 0;
                    set_state(&mut s, state.into(), detail)
                }
                Ok(FromService::UpdateInfo(info)) => {
                    let mut s = lock(&self.inner.shared);
                    (s.update != info).then(|| {
                        log::info!("service: update: {info:?}");
                        s.update = info.clone();
                        Change::Update(info)
                    })
                }
                Ok(FromService::Advert(a)) => Some(Change::Advert(a)),
                Err(e) => {
                    log::warn!("service: message {:02X?} ignored: {e:?}", message.first());
                    None
                }
            };
            if let Some(c) = change {
                on_change(c);
            }
        }
    }

    /// Waits `delay` unless the client stops first; false when it stopped.
    fn wait(&self, delay: Duration) -> bool {
        let s = lock(&self.inner.shared);
        let (mut s, _) = self.inner.wake.wait_timeout_while(s, delay, |s| !s.stopped && !s.reconnect).unwrap_or_else(|e| e.into_inner());
        s.reconnect = false;
        !s.stopped
    }
}

fn classify(status: Result<(u32, u32), i32>, pipe_error: Option<i32>) -> String {
    use windows_sys::Win32::System::Services::*;
    match status {
        Err(1060) => "missing".into(),
        Err(5) => "denied".into(),
        Err(code) => format!("scm:{code}"),
        Ok((SERVICE_STOPPED, code)) => format!("stopped:{code}"),
        Ok((SERVICE_START_PENDING | SERVICE_STOP_PENDING, _)) => "pending".into(),
        Ok((SERVICE_RUNNING, _)) if pipe_error == Some(5) => "denied".into(),
        Ok((SERVICE_RUNNING, _)) => format!("pipe:{}", pipe_error.unwrap_or_default()),
        Ok((other, _)) => format!("state:{other}"),
    }
}

fn diagnose(error: Option<i32>) -> String {
    let status = crate::pipe::service_status(wair_ipc::SERVICE_NAME)
        .map(|s| (s.dwCurrentState, s.dwWin32ExitCode)).map_err(|e| e.raw_os_error().unwrap_or_default());
    if matches!(status, Ok((windows_sys::Win32::System::Services::SERVICE_STOPPED, _))) && disabled() {
        return "disabled".into();
    }
    classify(status, error)
}

fn disabled() -> bool {
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: the DWORD buffer and its declared size agree.
    let err = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, w!(r"SYSTEM\CurrentControlSet\Services\WPodsService"), w!("Start"),
            RRF_RT_REG_DWORD, None, Some((&raw mut value).cast()), Some(&mut size))
    };
    err == ERROR_SUCCESS && value == 4
}

/// Called only on explicit user action. Do not reinstall, change startup policy,
/// restart a running service, or take over an adapter before the required reboot.
pub fn request_start() -> io::Result<()> {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_HIDE};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    if waits_for_restart() || flag(w!("Uninstalling")) || !diagnose(None).starts_with("stopped:") {
        return Err(io::Error::other("service is no longer eligible for start"));
    }
    let mut buf = [0u16; 32768];
    // SAFETY: writable buffer with its length in UTF-16 code units.
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len == 0 || len >= buf.len() { return Err(io::Error::last_os_error()); }
    let exe = windows::core::HSTRING::from(format!(r"{}\sc.exe", String::from_utf16_lossy(&buf[..len])));
    // SAFETY: only the Windows binary and constant arguments are used. UAC prompts the user.
    let result = unsafe { ShellExecuteW(None, w!("runas"), &exe, w!("start WPodsService"), None, SW_HIDE) };
    if result.0 as isize <= 32 { return Err(io::Error::last_os_error()); }
    Ok(())
}

fn hd_voice_what(address: u64, on: bool) -> String {
    format!("HD voice {} for {}", if on { "on" } else { "off" }, wair_core::mac::format(address))
}

/// Writes under the lock, as the C# did; a failure is only logged (the read loop sees the broken
/// pipe and reconnects).
fn send_locked(s: &Shared, message: &ToService, what: &str) -> bool {
    let Some(pipe) = &s.pipe else {
        log::warn!("service: {what}: service pipe not open");
        return false;
    };
    log::info!("service: {what}");
    if let Err(e) = pipe.write_within(&message.encode(), Some(WRITE_TIMEOUT)) {
        log::warn!("service: {what}: write failed: {e}");
        return false;
    }
    true
}

fn set_state(s: &mut Shared, state: State, detail: String) -> Option<Change> {
    if s.state == Some(state) && s.detail == detail {
        return None;
    }
    log::info!("service: state {:?} -> {state:?} (\"{detail}\")", s.state);
    if s.state != Some(state) { s.retry_sent = false; }
    s.state = Some(state);
    s.detail = detail.clone();
    Some(Change::State { state, detail })
}

/// The next reconnect's delay, doubling the following one.
fn schedule(s: &mut Shared) -> Duration {
    let delay = Duration::from_millis(1000 << s.failures);
    log::info!("service: reconnect in {} ms", delay.as_millis());
    s.failures = (s.failures + 1).min(MAX_BACKOFF_SHIFT);
    delay
}

/// A DWORD flag of `HKLM\SOFTWARE\WPods\Service` is 1.
fn flag(name: PCWSTR) -> bool {
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: `value` holds the 4 bytes a REG_DWORD needs; the strings are static and NUL-terminated.
    let e = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\WPods\Service"),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    e == ERROR_SUCCESS && value == 1
}

/// The service's Guard gave the adapter back to Windows' driver (error B2).
pub fn guard_tripped() -> bool { flag(w!("GuardTripped")) }

/// Setup installed usbip-win2, so the service starts only after the next Windows restart.
pub fn waits_for_restart() -> bool {
    restart_required(flag(w!("WaitsForRestart")), flag(w!("RestartScoped")), restart_marker_present)
}

fn restart_required(pending: bool, scoped: bool, marker: impl FnOnce() -> bool) -> bool {
    pending && (!scoped || marker())
}

fn restart_marker_present() -> bool {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{HKEY, KEY_READ, RegCloseKey, RegOpenKeyExW};
    let mut key = HKEY::default();
    // SAFETY: key receives the handle and is closed once on success.
    let result = unsafe {
        RegOpenKeyExW(HKEY_LOCAL_MACHINE, w!(r"SOFTWARE\WPods\Service\RestartThisBoot"), None, KEY_READ, &mut key)
    };
    if result == ERROR_SUCCESS {
        // SAFETY: RegOpenKeyExW succeeded above.
        unsafe { let _ = RegCloseKey(key); }
    }
    result != ERROR_FILE_NOT_FOUND
}

#[cfg(test)]
mod tests;
