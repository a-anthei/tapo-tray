//! On-demand native Win32 control window and compact modal dialogs.
//!
//! Zero GPU context, zero WebView, zero hidden child HWNDs at idle:
//! - Created via `CreateWindowExW` only when opened from the system tray.
//! - Completely destroyed via `DestroyWindow` when closed (`X` or `Esc`),
//!   releasing all child HWNDs, fonts, and GDI brushes immediately.

use std::ptr;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontIndirectW, CreateSolidBrush, DeleteObject, GetSysColorBrush, InvalidateRect,
    SetBkMode, COLOR_BTNFACE, HBRUSH, HDC, HFONT, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    ChooseColorW, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW,
};
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, EM_SETLIMITTEXT, TBM_SETPAGESIZE, TBM_SETPOS, TBM_SETRANGEMAX,
    TBM_SETRANGEMIN, TBS_HORZ, TBS_NOTICKS, TB_BOTTOM, TB_ENDTRACK, TB_LINEDOWN, TB_LINEUP,
    TB_PAGEDOWN, TB_PAGEUP, TB_THUMBPOSITION, TB_THUMBTRACK, TB_TOP, TRACKBAR_CLASSW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, IsDialogMessageW, KillTimer, LoadCursorW,
    MessageBoxW, PostMessageW, RegisterClassW, SendMessageW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, ShowWindow, SystemParametersInfoW, TranslateMessage, BM_GETCHECK,
    BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CBN_SELCHANGE,
    CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL, ES_PASSWORD, GWLP_USERDATA, HICON, HMENU, IDC_ARROW,
    MB_ICONERROR, MB_OK, MSG, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SPI_GETWORKAREA, SW_SHOW,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_HSCROLL, WM_KEYDOWN, WM_NCCREATE,
    WM_NCDESTROY, WM_SETFONT, WM_TIMER, WM_USER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::color::{
    clamp_brightness, clamp_kelvin, colorref_to_rgb, format_hex_rgb, kelvin_to_rgb, parse_hex_rgb,
    rgb_to_colorref, rgb_to_tapo_color, tapo_hs_to_rgb, ColorTarget, MAX_BRIGHTNESS, MAX_KELVIN,
    MIN_BRIGHTNESS, MIN_KELVIN,
};
use crate::config::{BulbGroup, Preset, PresetMode};
use crate::tapo_client::{BulbAction, BulbSnapshot, TapoCredentials};
use crate::win32::{
    autostart, get_window_text, set_window_text, to_wide, CONTROL_CLASS_NAME, DIALOG_CLASS_NAME,
    GROUP_DIALOG_CLASS_NAME, WM_APP_OPEN_CREDS,
};
use crate::worker::{AppCommand, BulbTarget, UiSnapshot, WorkerHandle};

const TBM_GETPOS: u32 = WM_USER;
const SS_LEFT: u32 = 0x0000;
const SS_SUNKEN: u32 = 0x1000;

/// One-shot Win32 timer IDs for trailing-edge slider debouncing (killed immediately on fire).
const IDT_BRIGHT_DEBOUNCE: usize = 1;
const IDT_KELVIN_DEBOUNCE: usize = 2;
/// Trailing debounce window after the last slider input before dispatching to LAN bulbs.
const SLIDER_DEBOUNCE_MS: u32 = 250;

// Control IDs for the main control window.
const IDC_TARGET_COMBO: usize = 101;
const IDC_DISCOVER_BTN: usize = 102;
const IDC_CREDS_BTN: usize = 103;
const IDC_ON_BTN: usize = 104;
const IDC_OFF_BTN: usize = 105;
const IDC_TOGGLE_BTN: usize = 106;
const IDC_BRIGHT_SLIDER: usize = 107;
const IDC_KELVIN_SLIDER: usize = 108;
const IDC_SWATCH: usize = 109;
const IDC_PICK_COLOR_BTN: usize = 110;
const IDC_HEX_EDIT: usize = 111;
const IDC_HEX_APPLY_BTN: usize = 112;
const IDC_PRESET_COMBO: usize = 113;
const IDC_PRESET_APPLY_BTN: usize = 114;
const IDC_PRESET_SAVE_BTN: usize = 115;
const IDC_PRESET_DEL_BTN: usize = 116;
const IDC_AUTOSTART_CHK: usize = 117;
const IDC_REFRESH_BTN: usize = 118;
const IDC_GROUPS_BTN: usize = 119;

// Control IDs for modal dialogs.
const IDC_DLG_OK: usize = 201;
const IDC_DLG_CANCEL: usize = 202;
const IDC_DLG_CLEAR: usize = 203;
const IDC_DLG_EDIT_1: usize = 204;
const IDC_DLG_EDIT_2: usize = 205;

// Control IDs for the Manage Bulb Groups dialog.
const IDC_GRP_COMBO: usize = 301;
const IDC_GRP_NAME_EDIT: usize = 302;
const IDC_GRP_SAVE_BTN: usize = 303;
const IDC_GRP_DEL_BTN: usize = 304;
const IDC_GRP_CLOSE_BTN: usize = 305;
const IDC_GRP_BULB_BASE: usize = 400;

#[inline]
fn scale(px: i32, dpi: u32) -> i32 {
    (((px as i64 * dpi as i64) + 48) / 96) as i32
}

fn create_system_message_font(dpi: u32) -> HFONT {
    unsafe {
        let mut ncm: NONCLIENTMETRICSW = std::mem::zeroed();
        ncm.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            ncm.cbSize,
            (&mut ncm as *mut NONCLIENTMETRICSW).cast(),
            0,
        ) != 0
        {
            // Scale height slightly if window DPI differs from system default 96.
            let mut lf = ncm.lfMessageFont;
            if lf.lfHeight == 0 {
                lf.lfHeight = -scale(12, dpi);
            }
            CreateFontIndirectW(&lf)
        } else {
            ptr::null_mut()
        }
    }
}

/// Registers the Win32 classes for the control panel and modal dialogs.
pub(crate) fn register_window_classes(hinstance: HINSTANCE, icon: HICON) {
    let ctrl_class = to_wide(CONTROL_CLASS_NAME);
    let dlg_class = to_wide(DIALOG_CLASS_NAME);
    let grp_class = to_wide(GROUP_DIALOG_CLASS_NAME);
    unsafe {
        let cursor = LoadCursorW(ptr::null_mut(), IDC_ARROW);
        let bg = (COLOR_BTNFACE + 1) as usize as HBRUSH;

        let wc_ctrl = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(control_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: bg,
            lpszMenuName: ptr::null(),
            lpszClassName: ctrl_class.as_ptr(),
        };
        RegisterClassW(&wc_ctrl);

        let wc_dlg = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(dialog_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: bg,
            lpszMenuName: ptr::null(),
            lpszClassName: dlg_class.as_ptr(),
        };
        RegisterClassW(&wc_dlg);

        let wc_grp = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(group_dialog_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: bg,
            lpszMenuName: ptr::null(),
            lpszClassName: grp_class.as_ptr(),
        };
        RegisterClassW(&wc_grp);
    }
}

struct ControlWindowState {
    owner_hwnd: HWND,
    worker: Arc<WorkerHandle>,
    on_destroyed: Box<dyn Fn()>,
    font: HFONT,
    swatch_brush: HBRUSH,
    swatch_colorref: COLORREF,

    target_combo: HWND,
    bright_label: HWND,
    bright_slider: HWND,
    kelvin_label: HWND,
    kelvin_slider: HWND,
    swatch_static: HWND,
    hex_edit: HWND,
    preset_combo: HWND,
    autostart_chk: HWND,
    status_label: HWND,

    /// Targets corresponding 1:1 with `target_combo` entries (All, Groups..., Bulbs...).
    target_entries: Vec<BulbTarget>,
    last_target_labels: Vec<String>,
    last_preset_labels: Vec<String>,
    selected_target: BulbTarget,
    current_brightness: u8,
    current_mode: PresetMode,
    custom_colors: [u32; 16],

    syncing_ui: bool,
    pending_bright: Option<(BulbTarget, u8)>,
    pending_kelvin: Option<(BulbTarget, u16)>,
    bright_inflight_seq: Option<u64>,
    kelvin_inflight_seq: Option<u64>,
}

impl ControlWindowState {
    fn set_swatch(&mut self, hwnd: HWND, r: u8, g: u8, b: u8) {
        let cr = rgb_to_colorref(r, g, b);
        if cr == self.swatch_colorref && !self.swatch_brush.is_null() {
            return;
        }
        unsafe {
            if !self.swatch_brush.is_null() {
                DeleteObject(self.swatch_brush);
            }
            self.swatch_brush = CreateSolidBrush(cr);
            self.swatch_colorref = cr;
            if !self.swatch_static.is_null() {
                InvalidateRect(self.swatch_static, ptr::null(), 1);
            }
            let _ = hwnd;
        }
        set_window_text(self.hex_edit, &format_hex_rgb(r, g, b));
    }

    unsafe fn flush_pending_bright(&mut self, hwnd: HWND) {
        KillTimer(hwnd, IDT_BRIGHT_DEBOUNCE);
        if let Some((target, brightness)) = self.pending_bright.take() {
            let seq = self.worker.next_seq();
            self.bright_inflight_seq = Some(seq);
            self.worker.send(AppCommand::ApplyAction {
                target,
                action: BulbAction::SetBrightness(brightness),
                seq,
            });
        }
    }

    unsafe fn flush_pending_kelvin(&mut self, hwnd: HWND) {
        KillTimer(hwnd, IDT_KELVIN_DEBOUNCE);
        if let Some((target, kelvin)) = self.pending_kelvin.take() {
            let seq = self.worker.next_seq();
            self.kelvin_inflight_seq = Some(seq);
            self.worker.send(AppCommand::ApplyAction {
                target,
                action: BulbAction::SetColorTemp(kelvin),
                seq,
            });
        }
    }

    unsafe fn cancel_pending_bright(&mut self, hwnd: HWND) {
        KillTimer(hwnd, IDT_BRIGHT_DEBOUNCE);
        self.pending_bright = None;
    }

    unsafe fn cancel_pending_kelvin(&mut self, hwnd: HWND) {
        KillTimer(hwnd, IDT_KELVIN_DEBOUNCE);
        self.pending_kelvin = None;
    }

    fn sync_from_snapshot(&mut self, hwnd: HWND, snap: &UiSnapshot) {
        self.syncing_ui = true;
        self.custom_colors = snap.custom_colors;

        // Release slider locks once the worker finishes our latest dispatched sequence.
        if let Some(seq) = self.bright_inflight_seq {
            if snap.last_completed_seq >= seq {
                self.bright_inflight_seq = None;
            }
        }
        if let Some(seq) = self.kelvin_inflight_seq {
            if snap.last_completed_seq >= seq {
                self.kelvin_inflight_seq = None;
            }
        }
        let bright_locked = self.pending_bright.is_some() || self.bright_inflight_seq.is_some();
        let kelvin_locked = self.pending_kelvin.is_some() || self.kelvin_inflight_seq.is_some();

        // 1. Rebuild target dropdown (All Bulbs -> Groups -> Individual Bulbs) only when labels change.
        let mut target_entries: Vec<BulbTarget> =
            Vec::with_capacity(1 + snap.groups.len() + snap.bulbs.len());
        let mut target_labels: Vec<String> =
            Vec::with_capacity(1 + snap.groups.len() + snap.bulbs.len());

        target_entries.push(BulbTarget::All);
        target_labels.push(format!("All Bulbs ({})", snap.bulbs.len()));

        for g in &snap.groups {
            let members: Vec<&BulbSnapshot> = snap
                .bulbs
                .iter()
                .filter(|b| g.device_ids.contains(&b.device_id))
                .collect();
            let on_count = members.iter().filter(|b| b.online && b.is_on).count();
            let total = members.len();
            target_entries.push(BulbTarget::Group(g.name.clone()));
            target_labels.push(format!("[Group] {} ({on_count}/{total} on)", g.name));
        }

        for b in &snap.bulbs {
            let state_txt = if !b.online {
                "Offline".to_string()
            } else if b.is_on {
                format!("ON {}%", b.brightness)
            } else {
                "OFF".to_string()
            };
            target_entries.push(BulbTarget::Device(b.device_id.clone()));
            target_labels.push(format!("{} — {} [{}]", b.display_name(), state_txt, b.ip));
        }

        self.target_entries = target_entries;
        let sel_idx = self
            .target_entries
            .iter()
            .position(|entry| match (entry, &self.selected_target) {
                (BulbTarget::All, BulbTarget::All) => true,
                (BulbTarget::Group(a), BulbTarget::Group(b)) => a.eq_ignore_ascii_case(b),
                (BulbTarget::Device(a), BulbTarget::Device(b)) => a == b,
                _ => false,
            })
            .unwrap_or_else(|| {
                self.selected_target = BulbTarget::All;
                0
            });

        unsafe {
            if target_labels != self.last_target_labels {
                SendMessageW(self.target_combo, CB_RESETCONTENT, 0, 0);
                for label in &target_labels {
                    let wide = to_wide(label);
                    SendMessageW(self.target_combo, CB_ADDSTRING, 0, wide.as_ptr() as LPARAM);
                }
                self.last_target_labels = target_labels;
                SendMessageW(self.target_combo, CB_SETCURSEL, sel_idx, 0);
            } else {
                let cur_sel = SendMessageW(self.target_combo, CB_GETCURSEL, 0, 0);
                if cur_sel != sel_idx as isize {
                    SendMessageW(self.target_combo, CB_SETCURSEL, sel_idx, 0);
                }
            }
        }

        // 2. Sync sliders + color preview from the active target (skipping locked sliders to prevent rubberbanding).
        let active_bulb = match &self.selected_target {
            BulbTarget::Device(id) => snap.bulbs.iter().find(|b| &b.device_id == id),
            BulbTarget::Group(name) => snap
                .groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(name))
                .and_then(|g| {
                    snap.bulbs
                        .iter()
                        .find(|b| b.online && g.device_ids.contains(&b.device_id))
                        .or_else(|| {
                            snap.bulbs
                                .iter()
                                .find(|b| g.device_ids.contains(&b.device_id))
                        })
                }),
            BulbTarget::All => snap
                .bulbs
                .iter()
                .find(|b| b.online)
                .or_else(|| snap.bulbs.first()),
        };

        if let Some(b) = active_bulb {
            if !bright_locked {
                self.current_brightness = clamp_brightness(b.brightness);
                unsafe {
                    SendMessageW(
                        self.bright_slider,
                        TBM_SETPOS,
                        1,
                        self.current_brightness as LPARAM,
                    );
                }
                set_window_text(
                    self.bright_label,
                    &format!("Brightness: {}%", self.current_brightness),
                );
            }

            if !kelvin_locked {
                if (MIN_KELVIN..=MAX_KELVIN).contains(&b.color_temp) {
                    let k = clamp_kelvin(b.color_temp);
                    self.current_mode = PresetMode::ColorTemp { kelvin: k };
                    let step = ((k - MIN_KELVIN) / 50) as LPARAM;
                    unsafe {
                        SendMessageW(self.kelvin_slider, TBM_SETPOS, 1, step);
                    }
                    set_window_text(self.kelvin_label, &format!("Color Temp: {k}K"));
                    let (r, g, bl) = kelvin_to_rgb(k);
                    self.set_swatch(hwnd, r, g, bl);
                } else if let (Some(h), Some(s)) = (b.hue, b.saturation) {
                    let sat = s.clamp(1, 100);
                    self.current_mode = PresetMode::HueSat {
                        hue: h,
                        saturation: sat,
                    };
                    set_window_text(
                        self.kelvin_label,
                        &format!("Color Temp: RGB Mode (H:{h}° S:{sat}%)"),
                    );
                    let (r, g, bl) = tapo_hs_to_rgb(h, sat);
                    self.set_swatch(hwnd, r, g, bl);
                }
            }
        }

        // 3. Rebuild presets dropdown only when preset list changes.
        let preset_labels: Vec<String> = snap
            .presets
            .iter()
            .map(|p| match p.mode {
                PresetMode::ColorTemp { kelvin } => {
                    format!("{} ({}K, {}%)", p.name, kelvin, p.brightness)
                }
                PresetMode::HueSat { hue, saturation } => {
                    format!(
                        "{} (H:{}° S:{}%, {}%)",
                        p.name, hue, saturation, p.brightness
                    )
                }
            })
            .collect();

        unsafe {
            if preset_labels != self.last_preset_labels {
                let prev_sel = SendMessageW(self.preset_combo, CB_GETCURSEL, 0, 0);
                SendMessageW(self.preset_combo, CB_RESETCONTENT, 0, 0);
                for label in &preset_labels {
                    let w = to_wide(label);
                    SendMessageW(self.preset_combo, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
                }
                if !preset_labels.is_empty() {
                    let clamped = if prev_sel >= 0 && (prev_sel as usize) < preset_labels.len() {
                        prev_sel as usize
                    } else {
                        0
                    };
                    SendMessageW(self.preset_combo, CB_SETCURSEL, clamped, 0);
                }
                self.last_preset_labels = preset_labels;
            }

            let checked = if autostart::is_enabled() {
                BST_CHECKED
            } else {
                BST_UNCHECKED
            };
            SendMessageW(self.autostart_chk, BM_SETCHECK, checked as WPARAM, 0);
        }

        // 4. Footer status text.
        set_window_text(self.status_label, &snap.status);
        self.syncing_ui = false;
    }

    fn apply_rgb(&mut self, hwnd: HWND, r: u8, g: u8, b: u8) {
        unsafe {
            self.cancel_pending_kelvin(hwnd);
        }
        self.set_swatch(hwnd, r, g, b);
        let seq = self.worker.next_seq();
        self.kelvin_inflight_seq = Some(seq);
        match rgb_to_tapo_color(r, g, b) {
            ColorTarget::HueSat { hue, saturation } => {
                self.current_mode = PresetMode::HueSat { hue, saturation };
                set_window_text(
                    self.kelvin_label,
                    &format!("Color Temp: RGB Mode (H:{hue}° S:{saturation}%)"),
                );
                self.worker.send(AppCommand::ApplyAction {
                    target: self.selected_target.clone(),
                    action: BulbAction::SetHueSat { hue, saturation },
                    seq,
                });
            }
            ColorTarget::ColorTemp(kelvin) => {
                self.current_mode = PresetMode::ColorTemp { kelvin };
                let step = ((kelvin - MIN_KELVIN) / 50) as LPARAM;
                self.syncing_ui = true;
                unsafe {
                    SendMessageW(self.kelvin_slider, TBM_SETPOS, 1, step);
                }
                self.syncing_ui = false;
                set_window_text(self.kelvin_label, &format!("Color Temp: {kelvin}K"));
                self.worker.send(AppCommand::ApplyAction {
                    target: self.selected_target.clone(),
                    action: BulbAction::SetColorTemp(kelvin),
                    seq,
                });
            }
        }
    }
}

/// Creates and displays the compact on-demand Win32 control window near the tray.
pub(crate) fn open_control_window(
    hinstance: HINSTANCE,
    owner_hwnd: HWND,
    worker: Arc<WorkerHandle>,
    on_destroyed: Box<dyn Fn()>,
) -> HWND {
    let class_w = to_wide(CONTROL_CLASS_NAME);
    let title_w = to_wide("Tapo Tray — L530E Controls");

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
    let ex_style = WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT;

    let state = Box::new(ControlWindowState {
        owner_hwnd,
        worker: Arc::clone(&worker),
        on_destroyed,
        font: ptr::null_mut(),
        swatch_brush: ptr::null_mut(),
        swatch_colorref: 0,
        target_combo: ptr::null_mut(),
        bright_label: ptr::null_mut(),
        bright_slider: ptr::null_mut(),
        kelvin_label: ptr::null_mut(),
        kelvin_slider: ptr::null_mut(),
        swatch_static: ptr::null_mut(),
        hex_edit: ptr::null_mut(),
        preset_combo: ptr::null_mut(),
        autostart_chk: ptr::null_mut(),
        status_label: ptr::null_mut(),
        target_entries: Vec::new(),
        last_target_labels: Vec::new(),
        last_preset_labels: Vec::new(),
        selected_target: BulbTarget::All,
        current_brightness: 80,
        current_mode: PresetMode::ColorTemp { kelvin: 2700 },
        custom_colors: [0x00FF_FFFF; 16],
        syncing_ui: false,
        pending_bright: None,
        pending_kelvin: None,
        bright_inflight_seq: None,
        kelvin_inflight_seq: None,
    });

    unsafe {
        let hwnd = CreateWindowExW(
            ex_style,
            class_w.as_ptr(),
            title_w.as_ptr(),
            style,
            0,
            0,
            440,
            390,
            owner_hwnd,
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        );

        if hwnd.is_null() {
            return ptr::null_mut();
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

        let dpi = {
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                96
            } else {
                d
            }
        };

        let mut rc = RECT {
            left: 0,
            top: 0,
            right: scale(420, dpi),
            bottom: scale(352, dpi),
        };
        AdjustWindowRectEx(&mut rc, style, 0, ex_style);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        // Anchor neatly at bottom-right above the Windows taskbar.
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
        let x = (work.right - win_w - scale(12, dpi)).max(work.left);
        let y = (work.bottom - win_h - scale(12, dpi)).max(work.top);

        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x,
            y,
            win_w,
            win_h,
            0,
        );

        build_control_children(hwnd, hinstance, dpi);

        let snap = worker.snapshot();
        refresh_control_window(hwnd, &snap);

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        worker.send(AppCommand::SetWindowOpen(true));
        worker.send(AppCommand::RefreshAll);

        hwnd
    }
}

/// Updates an open control window from the latest worker `UiSnapshot`.
pub(crate) fn refresh_control_window(hwnd: HWND, snap: &UiSnapshot) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
        if let Some(st) = ptr.as_mut() {
            st.sync_from_snapshot(hwnd, snap);
        }
    }
}

unsafe fn build_control_children(hwnd: HWND, hinstance: HINSTANCE, dpi: u32) {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
    let Some(st) = ptr.as_mut() else {
        return;
    };

    st.font = create_system_message_font(dpi);
    let font = st.font;
    let s = |v: i32| scale(v, dpi);

    let make = |class: &str,
                text: &str,
                style: u32,
                ex: u32,
                x: i32,
                y: i32,
                w: i32,
                h: i32,
                id: usize|
     -> HWND {
        let cw = to_wide(class);
        let tw = to_wide(text);
        unsafe {
            let child = CreateWindowExW(
                ex,
                cw.as_ptr(),
                tw.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                s(x),
                s(y),
                s(w),
                s(h),
                hwnd,
                id as HMENU,
                hinstance,
                ptr::null(),
            );
            if !font.is_null() && !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as WPARAM, 1);
            }
            child
        }
    };

    // Row 1: Target selector + Discover + Credentials
    make("STATIC", "Target:", SS_LEFT, 0, 12, 16, 52, 20, 0);
    st.target_combo = make(
        "COMBOBOX",
        "",
        CBS_DROPDOWNLIST as u32 | WS_TABSTOP,
        0,
        68,
        12,
        208,
        220,
        IDC_TARGET_COMBO,
    );
    make(
        "BUTTON",
        "Discover",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        282,
        12,
        66,
        24,
        IDC_DISCOVER_BTN,
    );
    make(
        "BUTTON",
        "Creds...",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        352,
        12,
        56,
        24,
        IDC_CREDS_BTN,
    );

    // Row 2: Power buttons
    make("STATIC", "Power:", SS_LEFT, 0, 12, 50, 52, 20, 0);
    make(
        "BUTTON",
        "Turn On",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        68,
        46,
        108,
        26,
        IDC_ON_BTN,
    );
    make(
        "BUTTON",
        "Turn Off",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        182,
        46,
        108,
        26,
        IDC_OFF_BTN,
    );
    make(
        "BUTTON",
        "Toggle",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        296,
        46,
        112,
        26,
        IDC_TOGGLE_BTN,
    );

    // Row 3: Brightness slider (1..=100)
    st.bright_label = make("STATIC", "Brightness: 80%", SS_LEFT, 0, 12, 84, 396, 18, 0);
    let tb_class = TRACKBAR_CLASSW;
    st.bright_slider = CreateWindowExW(
        0,
        tb_class,
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | TBS_HORZ | TBS_NOTICKS,
        s(12),
        s(102),
        s(396),
        s(28),
        hwnd,
        IDC_BRIGHT_SLIDER as HMENU,
        hinstance,
        ptr::null(),
    );
    SendMessageW(
        st.bright_slider,
        TBM_SETRANGEMIN,
        0,
        MIN_BRIGHTNESS as LPARAM,
    );
    SendMessageW(
        st.bright_slider,
        TBM_SETRANGEMAX,
        0,
        MAX_BRIGHTNESS as LPARAM,
    );
    SendMessageW(st.bright_slider, TBM_SETPAGESIZE, 0, 10);
    SendMessageW(st.bright_slider, TBM_SETPOS, 1, 80);

    // Row 4: Color temperature slider (2500..=6500K in 50K steps => 0..=80)
    st.kelvin_label = make(
        "STATIC",
        "Color Temp: 2700K",
        SS_LEFT,
        0,
        12,
        138,
        396,
        18,
        0,
    );
    st.kelvin_slider = CreateWindowExW(
        0,
        tb_class,
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | TBS_HORZ | TBS_NOTICKS,
        s(12),
        s(156),
        s(396),
        s(28),
        hwnd,
        IDC_KELVIN_SLIDER as HMENU,
        hinstance,
        ptr::null(),
    );
    let max_step = ((MAX_KELVIN - MIN_KELVIN) / 50) as LPARAM;
    SendMessageW(st.kelvin_slider, TBM_SETRANGEMIN, 0, 0);
    SendMessageW(st.kelvin_slider, TBM_SETRANGEMAX, 0, max_step);
    SendMessageW(st.kelvin_slider, TBM_SETPAGESIZE, 0, 4);
    SendMessageW(st.kelvin_slider, TBM_SETPOS, 1, 4);

    // Row 5: RGB swatch + native Windows color picker + Hex entry
    make("STATIC", "Color:", SS_LEFT, 0, 12, 200, 52, 20, 0);
    st.swatch_static = make("STATIC", "", WS_BORDER, 0, 68, 196, 44, 24, IDC_SWATCH);
    make(
        "BUTTON",
        "Pick Color...",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        118,
        196,
        98,
        24,
        IDC_PICK_COLOR_BTN,
    );
    st.hex_edit = make(
        "EDIT",
        "#FFC878",
        ES_AUTOHSCROLL as u32 | WS_TABSTOP,
        WS_EX_CLIENTEDGE,
        222,
        196,
        96,
        24,
        IDC_HEX_EDIT,
    );
    SendMessageW(st.hex_edit, EM_SETLIMITTEXT, 7, 0);
    make(
        "BUTTON",
        "Apply Hex",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        324,
        196,
        84,
        24,
        IDC_HEX_APPLY_BTN,
    );

    // Row 6: Quick presets
    make("STATIC", "Preset:", SS_LEFT, 0, 12, 240, 52, 20, 0);
    st.preset_combo = make(
        "COMBOBOX",
        "",
        CBS_DROPDOWNLIST as u32 | WS_TABSTOP,
        0,
        68,
        236,
        152,
        200,
        IDC_PRESET_COMBO,
    );
    make(
        "BUTTON",
        "Apply",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        226,
        236,
        56,
        24,
        IDC_PRESET_APPLY_BTN,
    );
    make(
        "BUTTON",
        "Save...",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        286,
        236,
        60,
        24,
        IDC_PRESET_SAVE_BTN,
    );
    make(
        "BUTTON",
        "Delete",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        350,
        236,
        58,
        24,
        IDC_PRESET_DEL_BTN,
    );

    // Row 7: Autostart + Groups + Refresh
    st.autostart_chk = make(
        "BUTTON",
        "Start with Windows",
        BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
        0,
        12,
        278,
        180,
        22,
        IDC_AUTOSTART_CHK,
    );
    make(
        "BUTTON",
        "Groups...",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        222,
        276,
        96,
        24,
        IDC_GROUPS_BTN,
    );
    make(
        "BUTTON",
        "Refresh",
        BS_PUSHBUTTON as u32 | WS_TABSTOP,
        0,
        324,
        276,
        84,
        24,
        IDC_REFRESH_BTN,
    );

    // Footer status bar
    st.status_label = make(
        "STATIC",
        "Ready.",
        SS_LEFT | SS_SUNKEN,
        0,
        12,
        316,
        396,
        24,
        0,
    );

    let (r, g, b) = kelvin_to_rgb(2700);
    st.set_swatch(hwnd, r, g, b);
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLORSTATIC => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            if let Some(st) = ptr.as_ref() {
                if (lparam as HWND) == st.swatch_static && !st.swatch_brush.is_null() {
                    return st.swatch_brush as LRESULT;
                }
            }
            let hdc = wparam as HDC;
            SetBkMode(hdc, TRANSPARENT as i32);
            GetSysColorBrush(COLOR_BTNFACE) as LRESULT
        }
        WM_KEYDOWN => {
            if wparam == usize::from(VK_ESCAPE) {
                DestroyWindow(hwnd);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_HSCROLL => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            if let Some(st) = ptr.as_mut() {
                if !st.syncing_ui {
                    handle_slider_scroll(hwnd, st, wparam, lparam as HWND);
                }
            }
            0
        }
        WM_TIMER => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            if let Some(st) = ptr.as_mut() {
                match wparam {
                    IDT_BRIGHT_DEBOUNCE => st.flush_pending_bright(hwnd),
                    IDT_KELVIN_DEBOUNCE => st.flush_pending_kelvin(hwnd),
                    _ => {}
                }
            }
            0
        }
        WM_COMMAND => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            if let Some(st) = ptr.as_mut() {
                if !st.syncing_ui {
                    let ctrl_id = wparam & 0xFFFF;
                    let code = ((wparam >> 16) & 0xFFFF) as u32;
                    handle_control_command(hwnd, st, ctrl_id, code);
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            if let Some(st) = ptr.as_mut() {
                // Flush any pending debounced slider edits before destroying the window.
                st.flush_pending_bright(hwnd);
                st.flush_pending_kelvin(hwnd);
                st.worker.send(AppCommand::SetWindowOpen(false));
                (st.on_destroyed)();
            }
            0
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ControlWindowState;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !ptr.is_null() {
                let st = Box::from_raw(ptr);
                if !st.font.is_null() {
                    DeleteObject(st.font);
                }
                if !st.swatch_brush.is_null() {
                    DeleteObject(st.swatch_brush);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn handle_slider_scroll(
    hwnd: HWND,
    st: &mut ControlWindowState,
    wparam: WPARAM,
    slider_hwnd: HWND,
) {
    let scroll_code = (wparam & 0xFFFF) as u32;
    let is_end = scroll_code == TB_ENDTRACK;
    let is_value_event = matches!(
        scroll_code,
        TB_THUMBTRACK
            | TB_THUMBPOSITION
            | TB_LINEUP
            | TB_LINEDOWN
            | TB_PAGEUP
            | TB_PAGEDOWN
            | TB_TOP
            | TB_BOTTOM
    );
    if !is_value_event && !is_end {
        return;
    }

    if slider_hwnd == st.bright_slider {
        let pos = SendMessageW(st.bright_slider, TBM_GETPOS, 0, 0) as i32;
        let brightness = clamp_brightness(pos.clamp(1, 100) as u8);
        if is_end {
            if let Some((_, prev)) = &st.pending_bright {
                if *prev != brightness {
                    st.current_brightness = brightness;
                    set_window_text(st.bright_label, &format!("Brightness: {brightness}%"));
                    st.pending_bright = Some((st.selected_target.clone(), brightness));
                    SetTimer(hwnd, IDT_BRIGHT_DEBOUNCE, SLIDER_DEBOUNCE_MS, None);
                }
            }
            return;
        }
        st.current_brightness = brightness;
        set_window_text(st.bright_label, &format!("Brightness: {brightness}%"));
        // Avoid resetting the countdown when TB_THUMBPOSITION repeats the final TB_THUMBTRACK value.
        let unchanged_release = scroll_code == TB_THUMBPOSITION
            && st.pending_bright.as_ref().map(|(_, v)| *v) == Some(brightness);
        if !unchanged_release {
            st.pending_bright = Some((st.selected_target.clone(), brightness));
            SetTimer(hwnd, IDT_BRIGHT_DEBOUNCE, SLIDER_DEBOUNCE_MS, None);
        }
    } else if slider_hwnd == st.kelvin_slider {
        let step = SendMessageW(st.kelvin_slider, TBM_GETPOS, 0, 0) as i32;
        let kelvin = clamp_kelvin(MIN_KELVIN + (step.clamp(0, 80) as u16) * 50);
        if is_end {
            if let Some((_, prev)) = &st.pending_kelvin {
                if *prev != kelvin {
                    st.current_mode = PresetMode::ColorTemp { kelvin };
                    set_window_text(st.kelvin_label, &format!("Color Temp: {kelvin}K"));
                    let (r, g, b) = kelvin_to_rgb(kelvin);
                    st.set_swatch(hwnd, r, g, b);
                    st.pending_kelvin = Some((st.selected_target.clone(), kelvin));
                    SetTimer(hwnd, IDT_KELVIN_DEBOUNCE, SLIDER_DEBOUNCE_MS, None);
                }
            }
            return;
        }
        st.current_mode = PresetMode::ColorTemp { kelvin };
        set_window_text(st.kelvin_label, &format!("Color Temp: {kelvin}K"));
        let (r, g, b) = kelvin_to_rgb(kelvin);
        st.set_swatch(hwnd, r, g, b);
        let unchanged_release = scroll_code == TB_THUMBPOSITION
            && st.pending_kelvin.as_ref().map(|(_, v)| *v) == Some(kelvin);
        if !unchanged_release {
            st.pending_kelvin = Some((st.selected_target.clone(), kelvin));
            SetTimer(hwnd, IDT_KELVIN_DEBOUNCE, SLIDER_DEBOUNCE_MS, None);
        }
    }
}

unsafe fn handle_control_command(
    hwnd: HWND,
    st: &mut ControlWindowState,
    ctrl_id: usize,
    notify_code: u32,
) {
    match ctrl_id {
        IDC_TARGET_COMBO if notify_code == CBN_SELCHANGE => {
            // Dispatch any pending debounced slider change for the previous target before switching.
            st.flush_pending_bright(hwnd);
            st.flush_pending_kelvin(hwnd);
            st.bright_inflight_seq = None;
            st.kelvin_inflight_seq = None;

            let sel = SendMessageW(st.target_combo, CB_GETCURSEL, 0, 0);
            if let Some(target) = usize::try_from(sel)
                .ok()
                .and_then(|idx| st.target_entries.get(idx))
                .cloned()
            {
                st.selected_target = target;
            } else {
                st.selected_target = BulbTarget::All;
            }
            let snap = st.worker.snapshot();
            st.sync_from_snapshot(hwnd, &snap);
        }
        IDC_DISCOVER_BTN if notify_code == BN_CLICKED => {
            st.worker.send(AppCommand::Discover);
        }
        IDC_REFRESH_BTN if notify_code == BN_CLICKED => {
            st.worker.send(AppCommand::RefreshAll);
        }
        IDC_GROUPS_BTN if notify_code == BN_CLICKED => {
            let snap = st.worker.snapshot();
            let initial_group = match &st.selected_target {
                BulbTarget::Group(name) => Some(name.as_str()),
                _ => None,
            };
            match show_groups_dialog(hwnd, &snap.bulbs, &snap.groups, initial_group) {
                GroupsOutcome::Save(group) => {
                    st.selected_target = BulbTarget::Group(group.name.clone());
                    st.worker.send(AppCommand::SaveGroup(group));
                }
                GroupsOutcome::Delete(name) => {
                    if matches!(&st.selected_target, BulbTarget::Group(cur) if cur.eq_ignore_ascii_case(&name))
                    {
                        st.selected_target = BulbTarget::All;
                    }
                    st.worker.send(AppCommand::DeleteGroup(name));
                }
                GroupsOutcome::Close => {}
            }
        }
        IDC_CREDS_BTN if notify_code == BN_CLICKED => {
            PostMessageW(st.owner_hwnd, WM_APP_OPEN_CREDS, 0, 0);
        }
        IDC_ON_BTN if notify_code == BN_CLICKED => {
            let seq = st.worker.next_seq();
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetPower(true),
                seq,
            });
        }
        IDC_OFF_BTN if notify_code == BN_CLICKED => {
            let seq = st.worker.next_seq();
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetPower(false),
                seq,
            });
        }
        IDC_TOGGLE_BTN if notify_code == BN_CLICKED => {
            let seq = st.worker.next_seq();
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::Toggle,
                seq,
            });
        }
        IDC_PICK_COLOR_BTN if notify_code == BN_CLICKED => {
            let mut cust = st.custom_colors;
            let mut cc = CHOOSECOLORW {
                lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
                hwndOwner: hwnd,
                hInstance: ptr::null_mut(),
                rgbResult: st.swatch_colorref,
                lpCustColors: cust.as_mut_ptr(),
                Flags: CC_RGBINIT | CC_FULLOPEN,
                lCustData: 0,
                lpfnHook: None,
                lpTemplateName: ptr::null(),
            };
            if ChooseColorW(&mut cc) != 0 {
                if cust != st.custom_colors {
                    st.custom_colors = cust;
                    st.worker.send(AppCommand::SaveCustomColors(cust));
                }
                let (r, g, b) = colorref_to_rgb(cc.rgbResult);
                st.apply_rgb(hwnd, r, g, b);
            }
        }
        IDC_HEX_APPLY_BTN if notify_code == BN_CLICKED => {
            let raw = get_window_text(st.hex_edit);
            if let Some((r, g, b)) = parse_hex_rgb(&raw) {
                st.apply_rgb(hwnd, r, g, b);
            } else {
                set_window_text(st.status_label, "Invalid hex color (expected #RRGGBB).");
            }
        }
        IDC_PRESET_APPLY_BTN if notify_code == BN_CLICKED => {
            st.cancel_pending_bright(hwnd);
            st.cancel_pending_kelvin(hwnd);
            let sel = SendMessageW(st.preset_combo, CB_GETCURSEL, 0, 0);
            let snap = st.worker.snapshot();
            if let Some(preset) = usize::try_from(sel).ok().and_then(|i| snap.presets.get(i)) {
                let seq = st.worker.next_seq();
                st.bright_inflight_seq = Some(seq);
                st.kelvin_inflight_seq = Some(seq);
                st.worker.send(AppCommand::ApplyPreset {
                    target: st.selected_target.clone(),
                    preset: preset.clone(),
                    seq,
                });
            }
        }
        IDC_PRESET_SAVE_BTN if notify_code == BN_CLICKED => {
            if let Some(name) = show_preset_name_dialog(hwnd) {
                let preset = Preset {
                    name,
                    brightness: st.current_brightness,
                    mode: st.current_mode,
                };
                st.worker.send(AppCommand::SavePreset(preset));
            }
        }
        IDC_PRESET_DEL_BTN if notify_code == BN_CLICKED => {
            let sel = SendMessageW(st.preset_combo, CB_GETCURSEL, 0, 0);
            let snap = st.worker.snapshot();
            if let Some(preset) = usize::try_from(sel).ok().and_then(|i| snap.presets.get(i)) {
                st.worker
                    .send(AppCommand::DeletePreset(preset.name.clone()));
            }
        }
        IDC_AUTOSTART_CHK if notify_code == BN_CLICKED => {
            let checked = SendMessageW(st.autostart_chk, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED;
            if let Err(err) = autostart::set_enabled(checked) {
                set_window_text(st.status_label, &format!("Autostart error: {err}"));
            } else {
                set_window_text(
                    st.status_label,
                    if checked {
                        "Enabled Start with Windows."
                    } else {
                        "Disabled Start with Windows."
                    },
                );
            }
        }
        _ => {}
    }
}

/// Outcome of the native Tapo credentials modal dialog.
pub(crate) enum CredentialsOutcome {
    Save(TapoCredentials),
    Clear,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogAction {
    Pending,
    Ok,
    Clear,
    Cancel,
}

struct ModalDialogState {
    font: HFONT,
    edit_1: HWND,
    edit_2: HWND,
    action: DialogAction,
}

/// Shows a lightweight native Win32 modal dialog for Tapo account credentials.
pub(crate) fn show_credentials_dialog(
    hinstance: HINSTANCE,
    owner: HWND,
    existing_email: &str,
) -> CredentialsOutcome {
    let mut result = CredentialsOutcome::Cancel;

    unsafe {
        let mut state = Box::new(ModalDialogState {
            font: ptr::null_mut(),
            edit_1: ptr::null_mut(),
            edit_2: ptr::null_mut(),
            action: DialogAction::Pending,
        });
        let state_ptr: *mut ModalDialogState = &mut *state;

        let hwnd = create_centered_dialog(
            hinstance,
            owner,
            "Tapo Account Credentials",
            360,
            195,
            state_ptr,
        );
        if hwnd.is_null() {
            return CredentialsOutcome::Cancel;
        }

        let dpi = {
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                96
            } else {
                d
            }
        };
        let s = |v: i32| scale(v, dpi);
        let font = create_system_message_font(dpi);
        state.font = font;

        let make = |class: &str,
                    text: &str,
                    style: u32,
                    ex: u32,
                    x: i32,
                    y: i32,
                    w: i32,
                    h: i32,
                    id: usize|
         -> HWND {
            let cw = to_wide(class);
            let tw = to_wide(text);
            let child = CreateWindowExW(
                ex,
                cw.as_ptr(),
                tw.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                s(x),
                s(y),
                s(w),
                s(h),
                hwnd,
                id as HMENU,
                hinstance,
                ptr::null(),
            );
            if !font.is_null() && !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as WPARAM, 1);
            }
            child
        };

        make(
            "STATIC",
            "Stored encrypted in Windows Credential Manager (local LAN auth only).",
            SS_LEFT,
            0,
            12,
            10,
            336,
            28,
            0,
        );
        make("STATIC", "Tapo Email:", SS_LEFT, 0, 12, 48, 86, 20, 0);
        state.edit_1 = make(
            "EDIT",
            existing_email,
            ES_AUTOHSCROLL as u32 | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            102,
            44,
            246,
            24,
            IDC_DLG_EDIT_1,
        );
        make("STATIC", "Password:", SS_LEFT, 0, 12, 84, 86, 20, 0);
        state.edit_2 = make(
            "EDIT",
            "",
            ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32 | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            102,
            80,
            246,
            24,
            IDC_DLG_EDIT_2,
        );

        make(
            "BUTTON",
            "Save & Discover",
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
            0,
            12,
            134,
            126,
            28,
            IDC_DLG_OK,
        );
        make(
            "BUTTON",
            "Clear Saved",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            148,
            134,
            96,
            28,
            IDC_DLG_CLEAR,
        );
        make(
            "BUTTON",
            "Cancel",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            254,
            134,
            94,
            28,
            IDC_DLG_CANCEL,
        );

        run_modal_loop(hwnd, owner, &mut state, |st| match st.action {
            DialogAction::Ok => {
                let email = get_window_text(st.edit_1);
                let password = get_window_text(st.edit_2);
                set_window_text(st.edit_2, "");
                let creds = TapoCredentials::new(email, password);
                if !creds.is_complete() {
                    let msg = to_wide("Please enter both your Tapo email and password.");
                    let cap = to_wide("Tapo Tray");
                    MessageBoxW(hwnd, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
                    st.action = DialogAction::Pending;
                    return false;
                }
                result = CredentialsOutcome::Save(creds);
                true
            }
            DialogAction::Clear => {
                result = CredentialsOutcome::Clear;
                true
            }
            DialogAction::Cancel => {
                result = CredentialsOutcome::Cancel;
                true
            }
            DialogAction::Pending => false,
        });

        if !state.font.is_null() {
            DeleteObject(state.font);
        }
    }

    result
}

/// Shows a tiny modal prompt asking for a preset name.
fn show_preset_name_dialog(owner: HWND) -> Option<String> {
    let mut name_out: Option<String> = None;

    unsafe {
        let hinstance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let mut state = Box::new(ModalDialogState {
            font: ptr::null_mut(),
            edit_1: ptr::null_mut(),
            edit_2: ptr::null_mut(),
            action: DialogAction::Pending,
        });
        let state_ptr: *mut ModalDialogState = &mut *state;

        let hwnd = create_centered_dialog(
            hinstance,
            owner,
            "Save Lighting Preset",
            320,
            128,
            state_ptr,
        );
        if hwnd.is_null() {
            return None;
        }

        let dpi = {
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                96
            } else {
                d
            }
        };
        let s = |v: i32| scale(v, dpi);
        let font = create_system_message_font(dpi);
        state.font = font;

        let make = |class: &str,
                    text: &str,
                    style: u32,
                    ex: u32,
                    x: i32,
                    y: i32,
                    w: i32,
                    h: i32,
                    id: usize|
         -> HWND {
            let cw = to_wide(class);
            let tw = to_wide(text);
            let child = CreateWindowExW(
                ex,
                cw.as_ptr(),
                tw.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                s(x),
                s(y),
                s(w),
                s(h),
                hwnd,
                id as HMENU,
                hinstance,
                ptr::null(),
            );
            if !font.is_null() && !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as WPARAM, 1);
            }
            child
        };

        make("STATIC", "Preset name:", SS_LEFT, 0, 12, 16, 84, 20, 0);
        state.edit_1 = make(
            "EDIT",
            "",
            ES_AUTOHSCROLL as u32 | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            98,
            12,
            210,
            24,
            IDC_DLG_EDIT_1,
        );
        SendMessageW(state.edit_1, EM_SETLIMITTEXT, 40, 0);

        make(
            "BUTTON",
            "Save",
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
            0,
            118,
            64,
            90,
            26,
            IDC_DLG_OK,
        );
        make(
            "BUTTON",
            "Cancel",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            218,
            64,
            90,
            26,
            IDC_DLG_CANCEL,
        );

        run_modal_loop(hwnd, owner, &mut state, |st| match st.action {
            DialogAction::Ok => {
                let raw = get_window_text(st.edit_1).trim().to_string();
                if raw.is_empty() {
                    st.action = DialogAction::Pending;
                    return false;
                }
                name_out = Some(raw);
                true
            }
            DialogAction::Cancel | DialogAction::Clear => true,
            DialogAction::Pending => false,
        });

        if !state.font.is_null() {
            DeleteObject(state.font);
        }
    }

    name_out
}

unsafe fn create_centered_dialog(
    hinstance: HINSTANCE,
    owner: HWND,
    title: &str,
    client_w: i32,
    client_h: i32,
    state_ptr: *mut ModalDialogState,
) -> HWND {
    let class_w = to_wide(DIALOG_CLASS_NAME);
    let title_w = to_wide(title);
    let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

    let hwnd = CreateWindowExW(
        ex_style,
        class_w.as_ptr(),
        title_w.as_ptr(),
        style,
        0,
        0,
        client_w,
        client_h,
        owner,
        ptr::null_mut(),
        hinstance,
        state_ptr.cast(),
    );
    if hwnd.is_null() {
        return ptr::null_mut();
    }

    let dpi = {
        let d = GetDpiForWindow(hwnd);
        if d == 0 {
            96
        } else {
            d
        }
    };
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: scale(client_w, dpi),
        bottom: scale(client_h, dpi),
    };
    AdjustWindowRectEx(&mut rc, style, 0, ex_style);
    let win_w = rc.right - rc.left;
    let win_h = rc.bottom - rc.top;

    let mut anchor = RECT {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    };
    if owner.is_null()
        || GetWindowRect(owner, &mut anchor) == 0
        || (anchor.right - anchor.left) <= 50
    {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut anchor as *mut RECT).cast(), 0);
    }

    let x = anchor.left + ((anchor.right - anchor.left) - win_w) / 2;
    let y = anchor.top + ((anchor.bottom - anchor.top) - win_h) / 2;

    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
        hwnd,
        ptr::null_mut(),
        x.max(0),
        y.max(0),
        win_w,
        win_h,
        0,
    );

    hwnd
}

unsafe fn run_modal_loop(
    hwnd: HWND,
    owner: HWND,
    state: &mut ModalDialogState,
    mut on_action: impl FnMut(&mut ModalDialogState) -> bool,
) {
    let disabled_owner = !owner.is_null();
    if disabled_owner {
        EnableWindow(owner, 0);
    }

    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    if !state.edit_1.is_null() {
        SetFocus(state.edit_1);
    }

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
        if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_ESCAPE) {
            state.action = DialogAction::Cancel;
        } else if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_RETURN) {
            state.action = DialogAction::Ok;
        } else if IsDialogMessageW(hwnd, &msg) == 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if state.action != DialogAction::Pending && on_action(state) {
            break;
        }
    }

    // Re-enable owner BEFORE destroying modal dialog so Windows keeps focus on owner.
    if disabled_owner {
        EnableWindow(owner, 1);
    }
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    DestroyWindow(hwnd);
    if disabled_owner {
        SetForegroundWindow(owner);
    }
}

unsafe extern "system" fn dialog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLORSTATIC => {
            SetBkMode(wparam as HDC, TRANSPARENT as i32);
            GetSysColorBrush(COLOR_BTNFACE) as LRESULT
        }
        WM_COMMAND => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ModalDialogState;
            if let Some(st) = ptr.as_mut() {
                let id = wparam & 0xFFFF;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if code == BN_CLICKED {
                    match id {
                        IDC_DLG_OK => st.action = DialogAction::Ok,
                        IDC_DLG_CLEAR => st.action = DialogAction::Clear,
                        IDC_DLG_CANCEL => st.action = DialogAction::Cancel,
                        _ => {}
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ModalDialogState;
            if let Some(st) = ptr.as_mut() {
                st.action = DialogAction::Cancel;
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

enum GroupsOutcome {
    Save(BulbGroup),
    Delete(String),
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupDialogAction {
    Pending,
    Save,
    Delete,
    Close,
}

struct GroupDialogState {
    font: HFONT,
    group_combo: HWND,
    name_edit: HWND,
    delete_btn: HWND,
    bulb_checks: Vec<(String, HWND)>,
    groups: Vec<BulbGroup>,
    action: GroupDialogAction,
}

impl GroupDialogState {
    unsafe fn load_selected_group(&self) {
        let sel = SendMessageW(self.group_combo, CB_GETCURSEL, 0, 0);
        if sel <= 0 {
            set_window_text(self.name_edit, "");
            for (_, chk) in &self.bulb_checks {
                SendMessageW(*chk, BM_SETCHECK, BST_UNCHECKED as WPARAM, 0);
            }
            EnableWindow(self.delete_btn, 0);
            return;
        }
        let idx = (sel - 1) as usize;
        if let Some(group) = self.groups.get(idx) {
            set_window_text(self.name_edit, &group.name);
            for (dev_id, chk) in &self.bulb_checks {
                let checked = if group.device_ids.contains(dev_id) {
                    BST_CHECKED
                } else {
                    BST_UNCHECKED
                };
                SendMessageW(*chk, BM_SETCHECK, checked as WPARAM, 0);
            }
            EnableWindow(self.delete_btn, 1);
        }
    }
}

/// Shows a simple native Win32 modal dialog for creating, editing, and deleting bulb groups.
fn show_groups_dialog(
    owner: HWND,
    bulbs: &[BulbSnapshot],
    groups: &[BulbGroup],
    initial_group: Option<&str>,
) -> GroupsOutcome {
    if bulbs.is_empty() {
        let msg = to_wide("Discover at least one bulb first before creating a group.");
        let cap = to_wide("Tapo Tray");
        unsafe {
            MessageBoxW(owner, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
        }
        return GroupsOutcome::Close;
    }

    let mut outcome = GroupsOutcome::Close;

    unsafe {
        let hinstance = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let visible_bulbs: Vec<&BulbSnapshot> = bulbs.iter().take(24).collect();
        let two_cols = visible_bulbs.len() > 8;
        let rows = if two_cols {
            visible_bulbs.len().div_ceil(2)
        } else {
            visible_bulbs.len()
        };

        let client_w = if two_cols { 440 } else { 360 };
        let list_top = 104i32;
        let row_h = 24i32;
        let btn_y = list_top + (rows as i32) * row_h + 14;
        let client_h = btn_y + 40;

        let mut state = Box::new(GroupDialogState {
            font: ptr::null_mut(),
            group_combo: ptr::null_mut(),
            name_edit: ptr::null_mut(),
            delete_btn: ptr::null_mut(),
            bulb_checks: Vec::with_capacity(visible_bulbs.len()),
            groups: groups.to_vec(),
            action: GroupDialogAction::Pending,
        });
        let state_ptr: *mut GroupDialogState = &mut *state;

        let class_w = to_wide(GROUP_DIALOG_CLASS_NAME);
        let title_w = to_wide("Manage Bulb Groups");
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex_style = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;

        let hwnd = CreateWindowExW(
            ex_style,
            class_w.as_ptr(),
            title_w.as_ptr(),
            style,
            0,
            0,
            client_w,
            client_h,
            owner,
            ptr::null_mut(),
            hinstance,
            state_ptr.cast(),
        );
        if hwnd.is_null() {
            return GroupsOutcome::Close;
        }

        let dpi = {
            let d = GetDpiForWindow(hwnd);
            if d == 0 {
                96
            } else {
                d
            }
        };
        let s = |v: i32| scale(v, dpi);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: s(client_w),
            bottom: s(client_h),
        };
        AdjustWindowRectEx(&mut rc, style, 0, ex_style);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        let mut anchor = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        if owner.is_null()
            || GetWindowRect(owner, &mut anchor) == 0
            || (anchor.right - anchor.left) <= 50
        {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut anchor as *mut RECT).cast(), 0);
        }
        let x = anchor.left + ((anchor.right - anchor.left) - win_w) / 2;
        let y = anchor.top + ((anchor.bottom - anchor.top) - win_h) / 2;
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x.max(0),
            y.max(0),
            win_w,
            win_h,
            0,
        );

        let font = create_system_message_font(dpi);
        state.font = font;

        let make = |class: &str,
                    text: &str,
                    ctrl_style: u32,
                    ex: u32,
                    cx: i32,
                    cy: i32,
                    cw: i32,
                    ch: i32,
                    id: usize|
         -> HWND {
            let class_wide = to_wide(class);
            let text_wide = to_wide(text);
            let child = CreateWindowExW(
                ex,
                class_wide.as_ptr(),
                text_wide.as_ptr(),
                WS_CHILD | WS_VISIBLE | ctrl_style,
                s(cx),
                s(cy),
                s(cw),
                s(ch),
                hwnd,
                id as HMENU,
                hinstance,
                ptr::null(),
            );
            if !font.is_null() && !child.is_null() {
                SendMessageW(child, WM_SETFONT, font as WPARAM, 1);
            }
            child
        };

        let field_w = client_w - 86;

        // Row 1: Existing group selector
        make("STATIC", "Group:", SS_LEFT, 0, 12, 16, 58, 20, 0);
        state.group_combo = make(
            "COMBOBOX",
            "",
            CBS_DROPDOWNLIST as u32 | WS_TABSTOP,
            0,
            74,
            12,
            field_w,
            200,
            IDC_GRP_COMBO,
        );
        let new_label = to_wide("<New Group>");
        SendMessageW(
            state.group_combo,
            CB_ADDSTRING,
            0,
            new_label.as_ptr() as LPARAM,
        );
        for g in &state.groups {
            let label = to_wide(&format!("{} ({} bulb(s))", g.name, g.device_ids.len()));
            SendMessageW(state.group_combo, CB_ADDSTRING, 0, label.as_ptr() as LPARAM);
        }

        // Row 2: Group name input
        make("STATIC", "Name:", SS_LEFT, 0, 12, 50, 58, 20, 0);
        state.name_edit = make(
            "EDIT",
            "",
            ES_AUTOHSCROLL as u32 | WS_TABSTOP,
            WS_EX_CLIENTEDGE,
            74,
            46,
            field_w,
            24,
            IDC_GRP_NAME_EDIT,
        );
        SendMessageW(state.name_edit, EM_SETLIMITTEXT, 40, 0);

        // Row 3: Bulb membership checkboxes
        make(
            "STATIC",
            "Bulbs in group:",
            SS_LEFT,
            0,
            12,
            82,
            client_w - 24,
            18,
            0,
        );
        let col_w = if two_cols {
            (client_w - 32) / 2
        } else {
            client_w - 24
        };
        for (i, bulb) in visible_bulbs.iter().enumerate() {
            let (col, row) = if two_cols {
                (i / rows, i % rows)
            } else {
                (0, i)
            };
            let cx = 12 + (col as i32) * (col_w + 8);
            let cy = list_top + (row as i32) * row_h;
            let label = format!("{} [{}]", bulb.display_name(), bulb.ip);
            let chk = make(
                "BUTTON",
                &label,
                BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
                0,
                cx,
                cy,
                col_w,
                22,
                IDC_GRP_BULB_BASE + i,
            );
            state.bulb_checks.push((bulb.device_id.clone(), chk));
        }

        // Bottom buttons
        make(
            "BUTTON",
            "Save Group",
            BS_DEFPUSHBUTTON as u32 | WS_TABSTOP,
            0,
            12,
            btn_y,
            106,
            28,
            IDC_GRP_SAVE_BTN,
        );
        state.delete_btn = make(
            "BUTTON",
            "Delete",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            128,
            btn_y,
            84,
            28,
            IDC_GRP_DEL_BTN,
        );
        make(
            "BUTTON",
            "Close",
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            0,
            client_w - 96,
            btn_y,
            84,
            28,
            IDC_GRP_CLOSE_BTN,
        );

        let initial_idx = initial_group
            .and_then(|target| {
                state
                    .groups
                    .iter()
                    .position(|g| g.name.eq_ignore_ascii_case(target))
                    .map(|i| i + 1)
            })
            .unwrap_or(0);
        SendMessageW(state.group_combo, CB_SETCURSEL, initial_idx, 0);
        state.load_selected_group();

        let disabled_owner = !owner.is_null();
        if disabled_owner {
            EnableWindow(owner, 0);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(state.name_edit);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_ESCAPE) {
                state.action = GroupDialogAction::Close;
            } else if msg.message == WM_KEYDOWN && msg.wParam == usize::from(VK_RETURN) {
                state.action = GroupDialogAction::Save;
            } else if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            match state.action {
                GroupDialogAction::Pending => {}
                GroupDialogAction::Save => {
                    let name = get_window_text(state.name_edit).trim().to_string();
                    let device_ids: Vec<String> = state
                        .bulb_checks
                        .iter()
                        .filter(|(_, chk)| {
                            SendMessageW(*chk, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    if name.is_empty() {
                        let m = to_wide("Please enter a group name (e.g., Ceiling).");
                        let c = to_wide("Tapo Tray");
                        MessageBoxW(hwnd, m.as_ptr(), c.as_ptr(), MB_OK | MB_ICONERROR);
                        state.action = GroupDialogAction::Pending;
                        continue;
                    }
                    if device_ids.is_empty() {
                        let m = to_wide("Please select at least one bulb for this group.");
                        let c = to_wide("Tapo Tray");
                        MessageBoxW(hwnd, m.as_ptr(), c.as_ptr(), MB_OK | MB_ICONERROR);
                        state.action = GroupDialogAction::Pending;
                        continue;
                    }
                    outcome = GroupsOutcome::Save(BulbGroup { name, device_ids });
                    break;
                }
                GroupDialogAction::Delete => {
                    let sel = SendMessageW(state.group_combo, CB_GETCURSEL, 0, 0);
                    if sel > 0 {
                        if let Some(group) = state.groups.get((sel - 1) as usize) {
                            outcome = GroupsOutcome::Delete(group.name.clone());
                            break;
                        }
                    }
                    state.action = GroupDialogAction::Pending;
                }
                GroupDialogAction::Close => {
                    outcome = GroupsOutcome::Close;
                    break;
                }
            }
        }

        if disabled_owner {
            EnableWindow(owner, 1);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd);
        if disabled_owner {
            SetForegroundWindow(owner);
        }
        if !state.font.is_null() {
            DeleteObject(state.font);
        }
    }

    outcome
}

unsafe extern "system" fn group_dialog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CTLCOLORSTATIC => {
            SetBkMode(wparam as HDC, TRANSPARENT as i32);
            GetSysColorBrush(COLOR_BTNFACE) as LRESULT
        }
        WM_COMMAND => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut GroupDialogState;
            if let Some(st) = ptr.as_mut() {
                let id = wparam & 0xFFFF;
                let code = ((wparam >> 16) & 0xFFFF) as u32;
                if id == IDC_GRP_COMBO && code == CBN_SELCHANGE {
                    st.load_selected_group();
                } else if code == BN_CLICKED {
                    match id {
                        IDC_GRP_SAVE_BTN => st.action = GroupDialogAction::Save,
                        IDC_GRP_DEL_BTN => st.action = GroupDialogAction::Delete,
                        IDC_GRP_CLOSE_BTN => st.action = GroupDialogAction::Close,
                        _ => {}
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut GroupDialogState;
            if let Some(st) = ptr.as_mut() {
                st.action = GroupDialogAction::Close;
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
