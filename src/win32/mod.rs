//! Native Windows (Win32) platform integration:
//! - Windows Credential Manager (`creds`)
//! - Active IPv4 adapter enumeration (`network`)
//! - HKCU startup registry entry (`autostart`)
//! - Procedural anti-aliased tray icons (`icon`)
//! - On-demand destroy-on-close Win32 control window + dialogs (`window`)
//! - OpenRGB-style system tray icon & menu (`tray`)

pub mod autostart;
pub mod creds;
pub mod icon;
pub mod network;
pub mod tray;
pub mod window;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowTextLengthW, GetWindowTextW, SetWindowTextW, WM_APP,
};

/// Tray icon callback message sent by `Shell_NotifyIconW`.
pub const WM_TRAYICON: u32 = WM_APP + 1;
/// Posted from the background worker thread when `UiSnapshot` changes.
pub const WM_APP_STATE_UPDATED: u32 = WM_APP + 2;
/// Posted to show/focus the control window (including from a duplicate launch).
pub const WM_APP_SHOW_CONTROLS: u32 = WM_APP + 3;
/// Posted to open the credentials modal dialog.
pub const WM_APP_OPEN_CREDS: u32 = WM_APP + 4;

/// Hidden top-level owner window class (receives `TaskbarCreated` broadcasts).
pub const OWNER_CLASS_NAME: &str = "TapoTrayOwnerClass";
/// Control panel window class.
pub const CONTROL_CLASS_NAME: &str = "TapoTrayControlClass";
/// Modal prompt dialog window class.
pub const DIALOG_CLASS_NAME: &str = "TapoTrayDialogClass";
/// Bulb group management modal dialog window class.
pub const GROUP_DIALOG_CLASS_NAME: &str = "TapoTrayGroupDialogClass";
/// Single-instance mutex name scoped to the current user session.
pub const SINGLE_INSTANCE_MUTEX: &str = "Local\\TapoTraySingleInstance";

/// Encodes a Rust `&str` as a null-terminated UTF-16 vector for Win32 `*W` APIs.
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Decodes a null-terminated UTF-16 pointer into a `String`.
///
/// # Safety
/// `ptr` must be null or point to a valid null-terminated UTF-16 string.
pub unsafe fn from_wide_ptr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf16_lossy(slice)
}

/// Reads the current text of a Win32 control or window.
pub(crate) fn get_window_text(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied as usize])
    }
}

/// Sets the text of a Win32 control or window.
pub(crate) fn set_window_text(hwnd: HWND, text: &str) {
    if hwnd.is_null() {
        return;
    }
    let wide = to_wide(text);
    unsafe {
        SetWindowTextW(hwnd, wide.as_ptr());
    }
}

/// Enables Per-Monitor V2 DPI scaling and registers Common Controls v6 classes.
pub fn init_process_ui() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
    }
}

/// Hints Windows to trim transient pages from the process working set once idle.
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
    }
}
