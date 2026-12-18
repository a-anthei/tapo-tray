//! Per-user "Start with Windows" toggle via `HKCU\...\CurrentVersion\Run`.
//! Does not require administrator privileges or UAC elevation.

use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

use crate::win32::to_wide;

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "TapoTray";

/// Returns `true` if `TapoTray` is registered to start automatically at logon.
pub fn is_enabled() -> bool {
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(VALUE_NAME);
    let mut hkey: HKEY = ptr::null_mut();

    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return false;
        }

        let mut value_type: u32 = 0;
        let mut size: u32 = 0;
        let status = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            ptr::null(),
            &mut value_type,
            ptr::null_mut(),
            &mut size,
        );
        RegCloseKey(hkey);
        status == ERROR_SUCCESS && value_type == REG_SZ && size > 2
    }
}

/// Enables or disables starting `tapo-tray.exe` with Windows.
pub fn set_enabled(enable: bool) -> Result<(), String> {
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(VALUE_NAME);
    let mut hkey: HKEY = ptr::null_mut();

    unsafe {
        let open_err = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if open_err != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW failed (error {open_err})"));
        }

        let result = if enable {
            let exe = current_exe_quoted()?;
            let wide = to_wide(&exe);
            let byte_len = (wide.len() * std::mem::size_of::<u16>()) as u32;
            let err = RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr().cast::<u8>(),
                byte_len,
            );
            if err == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed (error {err})"))
            }
        } else {
            let err = RegDeleteValueW(hkey, value_name.as_ptr());
            if err == ERROR_SUCCESS || err == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed (error {err})"))
            }
        };

        RegCloseKey(hkey);
        result
    }
}

fn current_exe_quoted() -> Result<String, String> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return Err("GetModuleFileNameW failed".to_string());
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    Ok(format!("\"{path}\""))
}
