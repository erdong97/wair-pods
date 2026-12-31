//! Open only this installation's registered, interactive Inno Setup uninstaller.
use std::{io, path::{Path, PathBuf}};
use windows::{
    Win32::{System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL}},
    core::{HSTRING, PCWSTR, w},
};

const KEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{08E1B0A8-4D58-46F6-B9EC-006F5CC3A69F}_is1");

fn target(app: &Path, registered: &str) -> Option<PathBuf> {
    let path = Path::new(registered.trim_matches('"'));
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let suffix = name.strip_prefix("unins")?.strip_suffix(".exe")?;
    if suffix.len() != 3 || !suffix.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let expected = app.parent()?.join(path.file_name()?);
    expected.to_str()?.eq_ignore_ascii_case(path.to_str()?).then_some(expected)
}

pub fn launch() -> io::Result<()> {
    let mut buf = vec![0u16; 32768];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: the buffer has the advertised capacity and all names are NUL terminated.
    unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("UninstallString"), RRF_RT_REG_SZ,
            None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes)).ok()?;
    }
    let registered = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]);
    let path = target(&std::env::current_exe()?, &registered)
        .filter(|p| p.is_file() && p.with_extension("dat").is_file())
        .ok_or_else(|| io::Error::other("Matching wair-pods uninstaller not found"))?;
    let file = HSTRING::from(path.as_os_str());
    // SAFETY: file stays alive for the call. Never forward registry arguments or use silent flags.
    let status = unsafe { ShellExecuteW(None, w!("open"), &file, w!("/HEARTCHECKED"), None, SW_SHOWNORMAL) };
    if status.0 as isize <= 32 { return Err(io::Error::last_os_error()); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_accept_an_interactive_uninstaller_beside_the_app() {
        let app = Path::new(r"D:\Test App\wair-pods.exe");
        assert_eq!(target(app, r#""D:\Test App\unins000.exe""#), Some(PathBuf::from(r"D:\Test App\unins000.exe")));
        for invalid in [r"D:\other\unins000.exe", r"D:\Test App\setup.exe",
            r#""D:\Test App\unins000.exe" /SILENT"#, r"unins000.exe", r"D:\Test App\uninsABC.exe"] {
            assert_eq!(target(app, invalid), None);
        }
    }
}
