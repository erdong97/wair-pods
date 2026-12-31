//! Rune handles argument forwarding within a desktop. The Bluetooth service
//! has just one control channel per pair across all interactive desktops.
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE},
    System::{RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId}, Threading::CreateMutexW},
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION},
};

pub struct Instance(HANDLE);
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: exclusive ownership of the handle returned by CreateMutexW.
        unsafe { CloseHandle(self.0); }
    }
}

pub fn session() -> Option<u32> {
    let mut id = 0;
    // SAFETY: valid output pointer for this process.
    (unsafe { ProcessIdToSessionId(std::process::id(), &mut id) } != 0).then_some(id)
}

fn secondary_startup(startup: bool, current: Option<u32>, console: u32) -> bool {
    startup && console != u32::MAX && current.is_some_and(|id| id != console)
}

pub fn claim(startup: bool) -> io::Result<Option<Instance>> {
    // SAFETY: no arguments or buffers.
    if secondary_startup(startup, session(), unsafe { WTSGetActiveConsoleSessionId() }) {
        return Ok(None);
    }
    acquire(r"Global\org.wair-pods.app.control")
}

fn acquire(name: &str) -> io::Result<Option<Instance>> {
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    // SAFETY: default security, NUL-terminated name. The handle's lifetime
    // keeps the name alive, including until process exit after a crash.
    let (handle, code) = unsafe {
        let h = CreateMutexW(ptr::null(), 0, wide.as_ptr());
        (h, GetLastError())
    };
    if handle.is_null() { return Err(io::Error::from_raw_os_error(code as i32)); }
    let guard = Instance(handle);
    if code == ERROR_ALREADY_EXISTS { return Ok(None); }
    Ok(Some(guard))
}

pub fn notice(message: &str) {
    let wide: Vec<_> = message.encode_utf16().chain([0]).collect();
    // SAFETY: both strings remain valid until the dialog closes.
    unsafe { MessageBoxW(ptr::null_mut(), wide.as_ptr(), windows_sys::w!("wair-pods"), MB_ICONINFORMATION); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_desktop_does_not_claim_on_login() {
        assert!(secondary_startup(true, Some(2), 1));
        assert!(!secondary_startup(true, Some(1), 1));
        assert!(!secondary_startup(false, Some(2), 1));
        assert!(!secondary_startup(true, Some(2), u32::MAX));
    }

    #[test]
    fn global_guard_excludes_competitor_and_allows_restart() {
        if let Ok(parent) = std::env::var("WPODS_MUTEX_TEST_PARENT") {
            let id: u32 = parent.parse().unwrap();
            assert!(acquire(&format!(r"Global\org.wair-pods.test.{id}")).unwrap().is_none());
            return;
        }
        let name = format!(r"Global\org.wair-pods.test.{}", std::process::id());
        let first = acquire(&name).unwrap().unwrap();
        assert!(acquire(&name).unwrap().is_none());
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "instance::tests::global_guard_excludes_competitor_and_allows_restart"])
            .env("WPODS_MUTEX_TEST_PARENT", std::process::id().to_string())
            .output().unwrap();
        assert!(child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        drop(first);
        assert!(acquire(&name).unwrap().is_some());
    }
}
