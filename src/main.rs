#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use std::ptr;
    use std::sync::Arc;

    use tapo_tray::config::{default_config_path, AppConfig};
    use tapo_tray::tapo_client::TapoBackend;
    use tapo_tray::win32::{
        self, creds, network, to_wide, tray, OWNER_CLASS_NAME, SINGLE_INSTANCE_MUTEX,
        WM_APP_SHOW_CONTROLS, WM_APP_STATE_UPDATED,
    };
    use tapo_tray::worker::{spawn_worker, WorkerHooks};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    win32::init_process_ui();

    // Enforce single instance; re-launching focuses the existing app's controls.
    let mutex_name = to_wide(SINGLE_INSTANCE_MUTEX);
    let mutex_handle = unsafe { CreateMutexW(ptr::null(), 0, mutex_name.as_ptr()) };
    if !mutex_handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let owner_class = to_wide(OWNER_CLASS_NAME);
        unsafe {
            let existing = FindWindowW(owner_class.as_ptr(), ptr::null());
            if !existing.is_null() {
                PostMessageW(existing, WM_APP_SHOW_CONTROLS, 0, 0);
            }
            CloseHandle(mutex_handle);
        }
        return;
    }

    let config_path = default_config_path();
    let config = AppConfig::load_from(&config_path).unwrap_or_default();
    let saved_creds = creds::load_credentials();
    let needs_creds = saved_creds.is_none();

    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };

    let _ = tray::run_tray_loop(
        hinstance,
        move |owner_hwnd| {
            // Convert HWND to usize so the notify closure is safely `Send + Sync`.
            let hwnd_raw = owner_hwnd as usize;
            let hooks = WorkerHooks {
                enumerate_interfaces: Box::new(network::enumerate_lan_ipv4_interfaces),
                notify_ui: Box::new(move || unsafe {
                    PostMessageW(
                        hwnd_raw as windows_sys::Win32::Foundation::HWND,
                        WM_APP_STATE_UPDATED,
                        0,
                        0,
                    );
                }),
                trim_working_set: Box::new(win32::trim_working_set),
                ..WorkerHooks::default()
            };

            Arc::new(spawn_worker(
                Arc::new(TapoBackend::new()),
                config,
                config_path,
                saved_creds,
                hooks,
            ))
        },
        needs_creds,
    );

    if !mutex_handle.is_null() {
        unsafe {
            CloseHandle(mutex_handle);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("tapo-tray is a native Windows 10/11 system tray application.");
    eprintln!("Build on Windows (or via GitHub Actions) with: cargo build --release");
    eprintln!("Run core unit tests on any platform with: cargo test");
}
