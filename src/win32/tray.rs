//! Native Windows system tray icon and OpenRGB-style popup menu.
//!
//! Runs a pure blocking `GetMessageW` event loop (0.0% idle CPU, zero timers)
//! and automatically recovers the tray icon on `TaskbarCreated` broadcasts if
//! `explorer.exe` restarts.

use std::cell::Cell;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    IsDialogMessageW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW,
    TrackPopupMenu, TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HICON, HMENU, MB_ICONERROR,
    MB_OK, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY,
    WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WS_OVERLAPPED,
};

use crate::tapo_client::BulbAction;
use crate::win32::{
    autostart, creds, icon, to_wide, window, OWNER_CLASS_NAME, WM_APP_OPEN_CREDS,
    WM_APP_SHOW_CONTROLS, WM_APP_STATE_UPDATED, WM_TRAYICON,
};
use crate::worker::{AppCommand, BulbTarget, UiSnapshot, WorkerHandle};

const TRAY_ICON_ID: u32 = 1;

// Static menu item command IDs.
const IDM_OPEN_CONTROLS: usize = 1001;
const IDM_ALL_ON: usize = 1002;
const IDM_ALL_OFF: usize = 1003;
const IDM_REDISCOVER: usize = 1004;
const IDM_CREDENTIALS: usize = 1005;
const IDM_AUTOSTART: usize = 1006;
const IDM_QUIT: usize = 1007;

// Dynamic menu command ID base (indexes into `TrayAppState::menu_actions`).
const IDM_DYNAMIC_BASE: usize = 2000;

enum TrayMenuAction {
    ApplyAction {
        target: BulbTarget,
        action: BulbAction,
    },
    ApplyPreset {
        target: BulbTarget,
        preset: crate::config::Preset,
    },
}

struct TrayAppState {
    hinstance: HINSTANCE,
    owner_hwnd: HWND,
    control_hwnd: Rc<Cell<HWND>>,
    worker: Arc<WorkerHandle>,
    icon_lit: HICON,
    icon_dim: HICON,
    currently_lit: bool,
    taskbar_created_msg: u32,
    creds_dialog_open: bool,
    /// Dynamic menu actions captured when the context menu opened.
    menu_actions: Vec<TrayMenuAction>,
}

impl TrayAppState {
    fn add_tray_icon(&self, snap: &UiSnapshot) {
        let icon_handle = if self.currently_lit {
            self.icon_lit
        } else {
            self.icon_dim
        };
        let nid = build_notify_icon_data(self.owner_hwnd, icon_handle, &format_tooltip(snap));
        unsafe {
            Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn update_tray_icon(&mut self, snap: &UiSnapshot) {
        let any_on = snap.bulbs.iter().any(|b| b.online && b.is_on);
        self.currently_lit = any_on;
        let icon_handle = if any_on { self.icon_lit } else { self.icon_dim };
        let nid = build_notify_icon_data(self.owner_hwnd, icon_handle, &format_tooltip(snap));
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn delete_tray_icon(&self) {
        let nid = build_notify_icon_data(self.owner_hwnd, ptr::null_mut(), "");
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn toggle_control_window(&mut self) {
        let existing = self.control_hwnd.get();
        if !existing.is_null() {
            unsafe {
                DestroyWindow(existing);
            }
            self.control_hwnd.set(ptr::null_mut());
        } else {
            self.open_or_focus_control_window();
        }
    }

    fn open_or_focus_control_window(&mut self) {
        let existing = self.control_hwnd.get();
        if !existing.is_null() {
            unsafe {
                SetForegroundWindow(existing);
            }
            return;
        }
        let cell = Rc::clone(&self.control_hwnd);
        let hwnd = window::open_control_window(
            self.hinstance,
            self.owner_hwnd,
            Arc::clone(&self.worker),
            Box::new(move || cell.set(ptr::null_mut())),
        );
        self.control_hwnd.set(hwnd);
    }

    fn open_credentials_modal(&mut self) {
        if self.creds_dialog_open {
            return;
        }
        self.creds_dialog_open = true;

        let parent = {
            let ctrl = self.control_hwnd.get();
            if !ctrl.is_null() {
                ctrl
            } else {
                self.owner_hwnd
            }
        };
        let existing_email = creds::load_credentials()
            .map(|c| c.email)
            .unwrap_or_default();

        match window::show_credentials_dialog(self.hinstance, parent, &existing_email) {
            window::CredentialsOutcome::Save(new_creds) => {
                if let Err(err) = creds::save_credentials(&new_creds) {
                    let msg = to_wide(&format!("Failed to save credentials:\n{err}"));
                    let cap = to_wide("Tapo Tray");
                    unsafe {
                        MessageBoxW(parent, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
                    }
                } else {
                    self.worker
                        .send(AppCommand::UpdateCredentials(Some(new_creds)));
                    self.worker.send(AppCommand::Discover);
                }
            }
            window::CredentialsOutcome::Clear => {
                let _ = creds::delete_credentials();
                self.worker.send(AppCommand::UpdateCredentials(None));
            }
            window::CredentialsOutcome::Cancel => {}
        }

        self.creds_dialog_open = false;
    }

    fn push_dynamic_action(&mut self, action: TrayMenuAction) -> usize {
        let id = IDM_DYNAMIC_BASE + self.menu_actions.len();
        self.menu_actions.push(action);
        id
    }

    fn show_context_menu(&mut self) {
        let snap = self.worker.snapshot();
        self.menu_actions.clear();

        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }

            append_item(menu, MF_STRING, IDM_OPEN_CONTROLS, "Open Controls");
            SetMenuDefaultItem(menu, IDM_OPEN_CONTROLS as u32, 0);
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());

            append_item(menu, MF_STRING, IDM_ALL_ON, "All Lights On");
            append_item(menu, MF_STRING, IDM_ALL_OFF, "All Lights Off");

            // Global Presets submenu (applies to All Bulbs)
            let preset_menu = CreatePopupMenu();
            if !preset_menu.is_null() {
                for preset in &snap.presets {
                    let id = self.push_dynamic_action(TrayMenuAction::ApplyPreset {
                        target: BulbTarget::All,
                        preset: preset.clone(),
                    });
                    let label = format!("{} ({}%)", preset.name, preset.brightness);
                    append_item(preset_menu, MF_STRING, id, &label);
                }
                let presets_w = to_wide("Presets");
                AppendMenuW(menu, MF_POPUP, preset_menu as usize, presets_w.as_ptr());
            }

            // Per-group submenus (Turn On / Turn Off / Toggle / Presets)
            if !snap.groups.is_empty() {
                AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                for group in &snap.groups {
                    let grp_menu = CreatePopupMenu();
                    if grp_menu.is_null() {
                        continue;
                    }
                    let target = BulbTarget::Group(group.name.clone());
                    let id_on = self.push_dynamic_action(TrayMenuAction::ApplyAction {
                        target: target.clone(),
                        action: BulbAction::SetPower(true),
                    });
                    let id_off = self.push_dynamic_action(TrayMenuAction::ApplyAction {
                        target: target.clone(),
                        action: BulbAction::SetPower(false),
                    });
                    let id_toggle = self.push_dynamic_action(TrayMenuAction::ApplyAction {
                        target: target.clone(),
                        action: BulbAction::Toggle,
                    });
                    append_item(grp_menu, MF_STRING, id_on, "Turn On");
                    append_item(grp_menu, MF_STRING, id_off, "Turn Off");
                    append_item(grp_menu, MF_STRING, id_toggle, "Toggle");
                    if !snap.presets.is_empty() {
                        AppendMenuW(grp_menu, MF_SEPARATOR, 0, ptr::null());
                        for preset in &snap.presets {
                            let pid = self.push_dynamic_action(TrayMenuAction::ApplyPreset {
                                target: target.clone(),
                                preset: preset.clone(),
                            });
                            let plabel = format!("{} ({}%)", preset.name, preset.brightness);
                            append_item(grp_menu, MF_STRING, pid, &plabel);
                        }
                    }

                    let members: Vec<_> = snap
                        .bulbs
                        .iter()
                        .filter(|b| group.device_ids.contains(&b.device_id))
                        .collect();
                    let on_count = members.iter().filter(|b| b.online && b.is_on).count();
                    let grp_label = format!("{} ({on_count}/{} on)", group.name, members.len());
                    let grp_w = to_wide(&grp_label);
                    AppendMenuW(menu, MF_POPUP, grp_menu as usize, grp_w.as_ptr());
                }
            }

            // Per-bulb quick toggles
            if !snap.bulbs.is_empty() {
                AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                for bulb in &snap.bulbs {
                    let check = if bulb.online && bulb.is_on {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    };
                    let label = if bulb.online {
                        if bulb.is_on {
                            format!("{} ({}%)", bulb.display_name(), bulb.brightness)
                        } else {
                            format!("{} (Off)", bulb.display_name())
                        }
                    } else {
                        format!("{} (Cached / Offline)", bulb.display_name())
                    };
                    let id = self.push_dynamic_action(TrayMenuAction::ApplyAction {
                        target: BulbTarget::Device(bulb.device_id.clone()),
                        action: BulbAction::Toggle,
                    });
                    append_item(menu, MF_STRING | check, id, &label);
                }
            } else {
                AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                append_item(menu, MF_STRING | MF_GRAYED, 0, "No bulbs discovered yet");
            }

            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            append_item(menu, MF_STRING, IDM_REDISCOVER, "Rediscover Bulbs");
            append_item(menu, MF_STRING, IDM_CREDENTIALS, "Credentials...");
            let auto_flag = if autostart::is_enabled() {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            append_item(
                menu,
                MF_STRING | auto_flag,
                IDM_AUTOSTART,
                "Start with Windows",
            );
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            append_item(menu, MF_STRING, IDM_QUIT, "Quit");

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            // Required by Win32 so clicking outside dismisses the tray menu cleanly.
            SetForegroundWindow(self.owner_hwnd);
            TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                self.owner_hwnd,
                ptr::null(),
            );
            PostMessageW(self.owner_hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }
    }

    fn handle_menu_command(&mut self, cmd_id: usize) {
        match cmd_id {
            IDM_OPEN_CONTROLS => self.open_or_focus_control_window(),
            IDM_ALL_ON => {
                let seq = self.worker.next_seq();
                self.worker.send(AppCommand::ApplyAction {
                    target: BulbTarget::All,
                    action: BulbAction::SetPower(true),
                    seq,
                });
            }
            IDM_ALL_OFF => {
                let seq = self.worker.next_seq();
                self.worker.send(AppCommand::ApplyAction {
                    target: BulbTarget::All,
                    action: BulbAction::SetPower(false),
                    seq,
                });
            }
            IDM_REDISCOVER => self.worker.send(AppCommand::Discover),
            IDM_CREDENTIALS => self.open_credentials_modal(),
            IDM_AUTOSTART => {
                let next = !autostart::is_enabled();
                let _ = autostart::set_enabled(next);
            }
            IDM_QUIT => unsafe {
                let ctrl = self.control_hwnd.get();
                if !ctrl.is_null() {
                    DestroyWindow(ctrl);
                    self.control_hwnd.set(ptr::null_mut());
                }
                self.delete_tray_icon();
                PostQuitMessage(0);
            },
            id if id >= IDM_DYNAMIC_BASE => {
                let idx = id - IDM_DYNAMIC_BASE;
                if let Some(entry) = self.menu_actions.get(idx) {
                    let seq = self.worker.next_seq();
                    match entry {
                        TrayMenuAction::ApplyAction { target, action } => {
                            self.worker.send(AppCommand::ApplyAction {
                                target: target.clone(),
                                action: *action,
                                seq,
                            });
                        }
                        TrayMenuAction::ApplyPreset { target, preset } => {
                            self.worker.send(AppCommand::ApplyPreset {
                                target: target.clone(),
                                preset: preset.clone(),
                                seq,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Creates the hidden tray owner window, attaches the system tray icon, and
/// runs the blocking Win32 message loop until the user clicks Quit.
pub fn run_tray_loop(
    worker_builder: impl FnOnce(HWND) -> Arc<WorkerHandle>,
    prompt_credentials_on_start: bool,
) -> Result<(), String> {
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let icon_lit = icon::create_bulb_icon(true);
    let icon_dim = icon::create_bulb_icon(false);
    window::register_window_classes(hinstance, icon_lit);

    let owner_class_w = to_wide(OWNER_CLASS_NAME);
    let taskbar_msg = unsafe {
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(owner_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon_lit,
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: owner_class_w.as_ptr(),
        };
        RegisterClassW(&wc);
        RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr())
    };

    // Create hidden top-level owner window (NOT HWND_MESSAGE so it receives
    // `TaskbarCreated` broadcasts if explorer.exe restarts).
    let title_w = to_wide("Tapo Tray");
    let owner_hwnd = unsafe {
        CreateWindowExW(
            0,
            owner_class_w.as_ptr(),
            title_w.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if owner_hwnd.is_null() {
        unsafe {
            if !icon_lit.is_null() {
                DestroyIcon(icon_lit);
            }
            if !icon_dim.is_null() {
                DestroyIcon(icon_dim);
            }
        }
        return Err("Failed to create tray owner window".to_string());
    }

    let worker = worker_builder(owner_hwnd);
    let initial_snap = worker.snapshot();

    let control_hwnd_cell = Rc::new(Cell::new(ptr::null_mut()));
    let mut app_state = Box::new(TrayAppState {
        hinstance,
        owner_hwnd,
        control_hwnd: Rc::clone(&control_hwnd_cell),
        worker,
        icon_lit,
        icon_dim,
        currently_lit: false,
        taskbar_created_msg: taskbar_msg,
        creds_dialog_open: false,
        menu_actions: Vec::new(),
    });

    app_state.add_tray_icon(&initial_snap);

    let state_ptr: *mut TrayAppState = &mut *app_state;
    unsafe {
        SetWindowLongPtrW(owner_hwnd, GWLP_USERDATA, state_ptr as isize);
        if prompt_credentials_on_start {
            PostMessageW(owner_hwnd, WM_APP_OPEN_CREDS, 0, 0);
        }
    }

    // Pure blocking Win32 message loop — 0.0% idle CPU.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            let ctrl = control_hwnd_cell.get();
            if !ctrl.is_null() {
                if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_ESCAPE) {
                    DestroyWindow(ctrl);
                    continue;
                }
                if IsDialogMessageW(ctrl, &msg) != 0 {
                    continue;
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        SetWindowLongPtrW(owner_hwnd, GWLP_USERDATA, 0);
        app_state.delete_tray_icon();
        DestroyWindow(owner_hwnd);
        if !app_state.icon_lit.is_null() {
            DestroyIcon(app_state.icon_lit);
        }
        if !app_state.icon_dim.is_null() {
            DestroyIcon(app_state.icon_dim);
        }
    }

    // Shut down worker cleanly if this is the last Arc reference.
    if let Ok(handle) = Arc::try_unwrap(app_state.worker) {
        handle.shutdown();
    }

    Ok(())
}

unsafe extern "system" fn owner_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(lparam as *const CREATESTRUCTW);
        if !cs.lpCreateParams.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayAppState;
    let Some(st) = ptr.as_mut() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };

    if st.taskbar_created_msg != 0 && msg == st.taskbar_created_msg {
        let snap = st.worker.snapshot();
        st.add_tray_icon(&snap);
        return 0;
    }

    match msg {
        WM_TRAYICON => {
            let event = (lparam & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => st.toggle_control_window(),
                WM_RBUTTONUP | WM_CONTEXTMENU => st.show_context_menu(),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            let cmd_id = wparam & 0xFFFF;
            st.handle_menu_command(cmd_id);
            0
        }
        WM_APP_STATE_UPDATED => {
            let snap = st.worker.snapshot();
            st.update_tray_icon(&snap);
            let ctrl = st.control_hwnd.get();
            if !ctrl.is_null() {
                window::refresh_control_window(ctrl, &snap);
            }
            0
        }
        WM_APP_SHOW_CONTROLS => {
            st.open_or_focus_control_window();
            0
        }
        WM_APP_OPEN_CREDS => {
            st.open_credentials_modal();
            0
        }
        WM_DESTROY => 0,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn append_item(menu: HMENU, flags: u32, id: usize, label: &str) {
    let wide = to_wide(label);
    AppendMenuW(menu, flags, id, wide.as_ptr());
}

fn build_notify_icon_data(hwnd: HWND, hicon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = hicon;

    let wide: Vec<u16> = tip.encode_utf16().take(nid.szTip.len() - 1).collect();
    nid.szTip[..wide.len()].copy_from_slice(&wide);
    nid
}

fn format_tooltip(snap: &UiSnapshot) -> String {
    if !snap.has_credentials {
        return "Tapo Tray — Sign in required".to_string();
    }
    if snap.auth_halted {
        return "Tapo Tray — Auth halted (check credentials)".to_string();
    }
    if snap.bulbs.is_empty() {
        return "Tapo Tray — No bulbs yet".to_string();
    }
    let on = snap.bulbs.iter().filter(|b| b.online && b.is_on).count();
    let total = snap.bulbs.len();
    format!("Tapo Tray — {on}/{total} on")
}
