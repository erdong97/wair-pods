//! Bluetooth audio input (A2DP Sink) via Windows' `AudioPlaybackConnection` API, so audio from
//! paired phones and tablets (iPhone, Android, iPad, etc.) plays through this PC's mixer to the
//! AirPods. Windows mixes all opened connections with local audio automatically.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Devices::Enumeration::DeviceInformation;
use windows::Foundation::TypedEventHandler;
use windows::Media::Audio::{
    AudioPlaybackConnection, AudioPlaybackConnectionOpenResultStatus, AudioPlaybackConnectionState,
};
use windows::core::{HSTRING, IInspectable, Result};

use crate::com;

/// Connection state of a paired Bluetooth audio source device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkStatus {
    Disconnected,
    Connecting,
    Connected,
    TimedOut,
    Denied,
    Failed,
}

/// A paired Bluetooth device capable of streaming audio to this PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSource {
    pub id: String,
    pub name: String,
    pub status: SinkStatus,
}

struct Entry {
    connection: AudioPlaybackConnection,
    token: i64,
    status: SinkStatus,
}

// `AudioPlaybackConnection` is an agile WinRT object; access is serialized behind this mutex.
struct AgileEntry(Entry);
unsafe impl Send for AgileEntry {}
unsafe impl Sync for AgileEntry {}

type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

struct Manager {
    entries: HashMap<String, AgileEntry>,
    on_change: Option<ChangeCallback>,
}

impl Default for Manager {
    fn default() -> Self { Self { entries: HashMap::new(), on_change: None } }
}

static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();

fn manager() -> &'static Mutex<Manager> { MANAGER.get_or_init(|| Mutex::new(Manager::default())) }

/// Registers a callback fired whenever a connection changes state remotely.
pub fn set_on_change(cb: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut m) = manager().lock() {
        m.on_change = Some(Arc::new(cb));
    }
}

fn notify_change() {
    let cb = manager().lock().ok().and_then(|m| m.on_change.clone());
    if let Some(cb) = cb {
        cb();
    }
}

/// Lists all paired Bluetooth devices that support `AudioPlaybackConnection`.
pub fn list_sources() -> Result<Vec<AudioSource>> {
    com::ensure_mta()?;
    let selector = AudioPlaybackConnection::GetDeviceSelector()?;
    let infos = DeviceInformation::FindAllAsyncAqsFilter(&selector)?.join()?;
    let states: HashMap<String, SinkStatus> = manager()
        .lock()
        .map(|m| m.entries.iter().map(|(k, v)| (k.clone(), v.0.status)).collect())
        .unwrap_or_default();
    let count = infos.Size()?;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let info = infos.GetAt(i)?;
        let id = info.Id()?.to_string();
        let name = info.Name()?.to_string();
        let status = states.get(&id).copied().unwrap_or(SinkStatus::Disconnected);
        out.push(AudioSource { id, name, status });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

/// Opens (or reuses) an `AudioPlaybackConnection` to the given device ID so its audio mixes into
/// Windows' default output.
pub fn connect(id: &str) -> Result<SinkStatus> {
    com::ensure_mta()?;
    let conn = {
        let existing = manager().lock().ok().and_then(|m| m.entries.get(id).map(|e| e.0.connection.clone()));
        if let Some(c) = existing {
            c
        } else {
            let h_id = HSTRING::from(id);
            let conn = AudioPlaybackConnection::TryCreateFromId(&h_id)?;
            let id_owned = id.to_string();
            let handler = TypedEventHandler::<AudioPlaybackConnection, IInspectable>::new(move |sender, _| {
                if let Some(c) = sender.as_ref()
                    && let Ok(state) = c.State()
                {
                    let mapped = match state {
                        AudioPlaybackConnectionState::Opened => SinkStatus::Connected,
                        AudioPlaybackConnectionState::Closed => SinkStatus::Disconnected,
                        _ => SinkStatus::Disconnected,
                    };
                    if let Ok(mut m) = manager().lock()
                        && let Some(entry) = m.entries.get_mut(&id_owned)
                    {
                        entry.0.status = mapped;
                    }
                    notify_change();
                }
                Ok(())
            });
            let token = conn.StateChanged(&handler)?;
            let started = conn.Start();
            if let Err(e) = started {
                let _ = conn.RemoveStateChanged(token);
                return Err(e);
            }
            if let Ok(mut m) = manager().lock() {
                m.entries.insert(id.to_string(), AgileEntry(Entry { connection: conn.clone(), token, status: SinkStatus::Connecting }));
            }
            conn
        }
    };
    let result = conn.Open()?;
    let status = map_open_status(result.Status()?);
    if let Ok(mut m) = manager().lock() {
        if status == SinkStatus::Connected {
            if let Some(entry) = m.entries.get_mut(id) {
                entry.0.status = SinkStatus::Connected;
            }
        } else if let Some(entry) = m.entries.remove(id) {
            let _ = entry.0.connection.RemoveStateChanged(entry.0.token);
            let _ = entry.0.connection.Close();
        }
    }
    Ok(status)
}

/// Closes the `AudioPlaybackConnection` for the given device ID, if open.
pub fn disconnect(id: &str) {
    let removed = manager().lock().ok().and_then(|mut m| m.entries.remove(id));
    if let Some(entry) = removed {
        let _ = entry.0.connection.RemoveStateChanged(entry.0.token);
        let _ = entry.0.connection.Close();
    }
}

/// Closes all open `AudioPlaybackConnection` handles.
pub fn disconnect_all() {
    let removed: Vec<AgileEntry> = manager()
        .lock()
        .ok()
        .map(|mut m| m.entries.drain().map(|(_, v)| v).collect())
        .unwrap_or_default();
    for entry in removed {
        let _ = entry.0.connection.RemoveStateChanged(entry.0.token);
        let _ = entry.0.connection.Close();
    }
}

fn map_open_status(status: AudioPlaybackConnectionOpenResultStatus) -> SinkStatus {
    match status {
        AudioPlaybackConnectionOpenResultStatus::Success => SinkStatus::Connected,
        AudioPlaybackConnectionOpenResultStatus::RequestTimedOut => SinkStatus::TimedOut,
        AudioPlaybackConnectionOpenResultStatus::DeniedBySystem => SinkStatus::Denied,
        _ => SinkStatus::Failed,
    }
}
