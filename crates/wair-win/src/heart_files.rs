//! Interactive CSV file picker and backup prompt, also available before the app starts.
use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, path::PathBuf};
use windows_sys::Win32::UI::{Input::KeyboardAndMouse::GetActiveWindow, Controls::Dialogs::*, WindowsAndMessaging::*};

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain([0]).collect() }

pub fn pick(save: bool, title: &str) -> io::Result<Option<PathBuf>> {
    let mut file = vec![0u16; 32768];
    let name = wide("Super-AirPods-heart.csv");
    if save { file[..name.len()].copy_from_slice(&name); }
    let title = wide(title);
    let filter = wide("CSV (*.csv)\0*.csv\0");
    let ext = wide("csv");
    // SAFETY: the active window belongs to the calling thread, or is null for the standalone prompt.
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: unsafe { GetActiveWindow() },
        lpstrFile: file.as_mut_ptr(), nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(), lpstrFilter: filter.as_ptr(), lpstrDefExt: ext.as_ptr(),
        Flags: OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | OFN_EXPLORER |
            if save { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    // SAFETY: all strings and the writable buffer outlive the modal call.
    let ok = unsafe { if save { GetSaveFileNameW(&mut dialog) } else { GetOpenFileNameW(&mut dialog) } };
    if ok == 0 {
        let error = unsafe { CommDlgExtendedError() };
        return if error == 0 { Ok(None) } else { Err(io::Error::other("CSV dialog failed")) };
    }
    let n = file.iter().position(|&v| v == 0).unwrap_or(file.len());
    let path = PathBuf::from(OsString::from_wide(&file[..n]));
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv")) {
        return Err(io::Error::other("Expected a CSV file"));
    }
    Ok(Some(path))
}

pub fn ask_backup(message: &str) -> Option<bool> {
    let text = wide(message);
    let title = wide(concat!("wair-pods ", env!("CARGO_PKG_VERSION")));
    // SAFETY: both NUL-terminated buffers live until the dialog returns.
    match unsafe { MessageBoxW(GetActiveWindow(), text.as_ptr(), title.as_ptr(), MB_YESNOCANCEL | MB_ICONQUESTION | MB_DEFBUTTON1) } {
        IDYES => Some(true),
        IDNO => Some(false),
        _ => None,
    }
}

pub fn error(message: &str) {
    let text = wide(message);
    let title = wide(concat!("wair-pods ", env!("CARGO_PKG_VERSION")));
    // SAFETY: both strings are NUL terminated and kept alive across the call.
    unsafe { MessageBoxW(GetActiveWindow(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR); }
}
