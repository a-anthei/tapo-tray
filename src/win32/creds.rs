//! Windows Credential Manager storage (DPAPI-encrypted per-user vault).
//!
//! Credentials are stored under generic target `"TapoTray:account"` and never
//! written to `config.json`. Password buffers are zeroized after use.

use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND};
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC,
};
use zeroize::Zeroize;

use crate::tapo_client::TapoCredentials;
use crate::win32::{from_wide_ptr, to_wide};

const TARGET_NAME: &str = "TapoTray:account";

/// Reads stored Tapo credentials from Windows Credential Manager.
pub fn load_credentials() -> Option<TapoCredentials> {
    let target = to_wide(TARGET_NAME);
    let mut cred_ptr: *mut CREDENTIALW = ptr::null_mut();

    unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) == 0 {
            return None;
        }
        if cred_ptr.is_null() {
            return None;
        }

        let cred = &*cred_ptr;
        let email = from_wide_ptr(cred.UserName);

        let password = if !cred.CredentialBlob.is_null() && cred.CredentialBlobSize > 0 {
            let bytes =
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
            if bytes.len().is_multiple_of(2) {
                let mut u16_buf: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                let s = String::from_utf16_lossy(&u16_buf);
                u16_buf.zeroize();
                s
            } else {
                String::from_utf8_lossy(bytes).into_owned()
            }
        } else {
            String::new()
        };

        CredFree(cred_ptr.cast());

        let creds = TapoCredentials::new(email, password);
        if creds.is_complete() {
            Some(creds)
        } else {
            None
        }
    }
}

/// Saves Tapo credentials into Windows Credential Manager (DPAPI-encrypted).
pub fn save_credentials(creds: &TapoCredentials) -> Result<(), String> {
    if !creds.is_complete() {
        return Err("Both Tapo email and password are required.".to_string());
    }

    let mut target = to_wide(TARGET_NAME);
    let mut username = to_wide(&creds.email);
    let mut comment = to_wide("TP-Link Tapo local LAN credentials for tapo-tray");

    // Store password as UTF-16LE bytes (Windows Credential Manager standard)
    // and explicitly zeroize temporary buffers after `CredWriteW`.
    let mut pw_utf16: Vec<u16> = creds.password.encode_utf16().collect();
    let mut pw_bytes: Vec<u8> = Vec::with_capacity(pw_utf16.len() * 2);
    for unit in &pw_utf16 {
        pw_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    pw_utf16.zeroize();

    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        Comment: comment.as_mut_ptr(),
        LastWritten: windows_sys::Win32::Foundation::FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        CredentialBlobSize: pw_bytes.len() as u32,
        CredentialBlob: pw_bytes.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: ptr::null_mut(),
        TargetAlias: ptr::null_mut(),
        UserName: username.as_mut_ptr(),
    };

    let ok = unsafe { CredWriteW(&cred, 0) };
    pw_bytes.zeroize();

    if ok == 0 {
        let code = unsafe { GetLastError() };
        Err(format!("CredWriteW failed (Win32 error {code})"))
    } else {
        Ok(())
    }
}

/// Deletes stored Tapo credentials from Windows Credential Manager.
pub fn delete_credentials() -> Result<(), String> {
    let target = to_wide(TARGET_NAME);
    unsafe {
        if CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
            let code = GetLastError();
            if code == ERROR_NOT_FOUND {
                return Ok(());
            }
            return Err(format!("CredDeleteW failed (Win32 error {code})"));
        }
    }
    Ok(())
}
