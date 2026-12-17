//! On-demand native Win32 control window and compact modal dialogs.
//!
//! Zero GPU context, zero WebView, zero hidden child HWNDs at idle:
//! - Created via `CreateWindowExW` only when opened from the system tray.
//! - Completely destroyed via `DestroyWindow` when closed (`X` or `Esc`),
//!   releasing all child HWNDs, fonts, and GDI brushes immediately.

use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    TBM_SETRANGEMIN, TBS_HORZ, TBS_NOTICKS, TB_ENDTRACK, TB_LINEDOWN, TB_LINEUP, TB_PAGEDOWN,
    TB_PAGEUP, TB_THUMBPOSITION, TB_THUMBTRACK, TRACKBAR_CLASSW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, IsDialogMessageW, LoadCursorW, MessageBoxW,
    PostMessageW, RegisterClassW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX,
    BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CBN_SELCHANGE, CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL,
    CB_RESETCONTENT, CB_SETCURSEL, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, ES_AUTOHSCROLL,
    ES_PASSWORD, GWLP_USERDATA, HICON, HMENU, IDC_ARROW, MB_ICONERROR, MB_OK, MSG,
    NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SPI_GETWORKAREA, SW_SHOW, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_HSCROLL, WM_KEYDOWN, WM_NCCREATE, WM_NCDESTROY, WM_SETFONT,
    WM_USER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_EX_CLIENTEDGE,
    WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::color::{
    clamp_brightness, clamp_kelvin, colorref_to_rgb, format_hex_rgb, kelvin_to_rgb, parse_hex_rgb,
    rgb_to_colorref, rgb_to_tapo_color, tapo_hs_to_rgb, ColorTarget, MAX_BRIGHTNESS, MAX_KELVIN,
    MIN_BRIGHTNESS, MIN_KELVIN,
};
use crate::config::{Preset, PresetMode};
use crate::tapo_client::{BulbAction, TapoCredentials};
use crate::win32::{
    autostart, get_window_text, set_window_text, to_wide, CONTROL_CLASS_NAME, DIALOG_CLASS_NAME,
    WM_APP_OPEN_CREDS,
};
use crate::worker::{AppCommand, BulbTarget, UiSnapshot, WorkerHandle};

const TBM_GETPOS: u32 = WM_USER;
const SS_LEFT: u32 = 0x0000;
const SS_SUNKEN: u32 = 0x1000;
const SLIDER_THROTTLE: Duration = Duration::from_millis(150);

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

// Control IDs for modal dialogs.
const IDC_DLG_OK: usize = 201;
const IDC_DLG_CANCEL: usize = 202;
const IDC_DLG_CLEAR: usize = 203;
const IDC_DLG_EDIT_1: usize = 204;
const IDC_DLG_EDIT_2: usize = 205;

#[inline]
fn scale(px: i32, dpi: u32) -> i32 {
    ((px as i64 * dpi as i64) + 48) / 96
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
pub fn register_window_classes(hinstance: HINSTANCE, icon: HICON) {
    let ctrl_class = to_wide(CONTROL_CLASS_NAME);
    let dlg_class = to_wide(DIALOG_CLASS_NAME);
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

    /// Index 0 = All Bulbs, index 1.. = `bulb_ids[idx - 1]`.
    bulb_ids: Vec<String>,
    selected_target: BulbTarget,
    current_brightness: u8,
    current_mode: PresetMode,
    custom_colors: [u32; 16],

    syncing_ui: bool,
    last_slider_send: Instant,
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

    fn sync_from_snapshot(&mut self, hwnd: HWND, snap: &UiSnapshot) {
        self.syncing_ui = true;
        self.custom_colors = snap.custom_colors;

        // 1. Rebuild target dropdown preserving previous selection if still present.
        self.bulb_ids = snap.bulbs.iter().map(|b| b.device_id.clone()).collect();
        unsafe {
            SendMessageW(self.target_combo, CB_RESETCONTENT, 0, 0);
            let all_label = to_wide(&format!("All Bulbs ({})", snap.bulbs.len()));
            SendMessageW(
                self.target_combo,
                CB_ADDSTRING,
                0,
                all_label.as_ptr() as LPARAM,
            );
            for b in &snap.bulbs {
                let state_txt = if !b.online {
                    "Offline".to_string()
                } else if b.is_on {
                    format!("ON {}%", b.brightness)
                } else {
                    "OFF".to_string()
                };
                let entry = to_wide(&format!("{} — {} [{}]", b.display_name(), state_txt, b.ip));
                SendMessageW(self.target_combo, CB_ADDSTRING, 0, entry.as_ptr() as LPARAM);
            }

            let sel_idx = match &self.selected_target {
                BulbTarget::All => 0usize,
                BulbTarget::Device(id) => self
                    .bulb_ids
                    .iter()
                    .position(|x| x == id)
                    .map(|i| i + 1)
                    .unwrap_or_else(|| {
                        self.selected_target = BulbTarget::All;
                        0
                    }),
            };
            SendMessageW(self.target_combo, CB_SETCURSEL, sel_idx, 0);
        }

        // 2. Sync sliders + color preview from the selected bulb (or first online bulb).
        let active_bulb = match &self.selected_target {
            BulbTarget::Device(id) => snap.bulbs.iter().find(|b| &b.device_id == id),
            BulbTarget::All => snap
                .bulbs
                .iter()
                .find(|b| b.online)
                .or_else(|| snap.bulbs.first()),
        };

        if let Some(b) = active_bulb {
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

        // 3. Rebuild presets dropdown preserving current index when possible.
        unsafe {
            let prev_sel = SendMessageW(self.preset_combo, CB_GETCURSEL, 0, 0);
            SendMessageW(self.preset_combo, CB_RESETCONTENT, 0, 0);
            for p in &snap.presets {
                let label = match p.mode {
                    PresetMode::ColorTemp { kelvin } => {
                        format!("{} ({}K, {}%)", p.name, kelvin, p.brightness)
                    }
                    PresetMode::HueSat { hue, saturation } => {
                        format!(
                            "{} (H:{}° S:{}%, {}%)",
                            p.name, hue, saturation, p.brightness
                        )
                    }
                };
                let w = to_wide(&label);
                SendMessageW(self.preset_combo, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
            }
            if !snap.presets.is_empty() {
                let clamped = if prev_sel >= 0 && (prev_sel as usize) < snap.presets.len() {
                    prev_sel as usize
                } else {
                    0
                };
                SendMessageW(self.preset_combo, CB_SETCURSEL, clamped, 0);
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
        self.set_swatch(hwnd, r, g, b);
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
                });
            }
        }
    }
}

/// Creates and displays the compact on-demand Win32 control window near the tray.
pub fn open_control_window(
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
        bulb_ids: Vec::new(),
        selected_target: BulbTarget::All,
        current_brightness: 80,
        current_mode: PresetMode::ColorTemp { kelvin: 2700 },
        custom_colors: [0x00FF_FFFF; 16],
        syncing_ui: false,
        last_slider_send: Instant::now() - SLIDER_THROTTLE,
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
pub fn refresh_control_window(hwnd: HWND, snap: &UiSnapshot) {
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

    // Row 7: Autostart + Refresh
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
            if let Some(st) = ptr.as_ref() {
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
    let is_final = matches!(
        scroll_code,
        TB_ENDTRACK | TB_THUMBPOSITION | TB_LINEUP | TB_LINEDOWN | TB_PAGEUP | TB_PAGEDOWN
    );
    let is_drag = scroll_code == TB_THUMBTRACK;
    if !is_final && !is_drag {
        return;
    }

    let should_send = is_final || st.last_slider_send.elapsed() >= SLIDER_THROTTLE;

    if slider_hwnd == st.bright_slider {
        let pos = SendMessageW(st.bright_slider, TBM_GETPOS, 0, 0) as i32;
        let brightness = clamp_brightness(pos.clamp(1, 100) as u8);
        st.current_brightness = brightness;
        set_window_text(st.bright_label, &format!("Brightness: {brightness}%"));
        if should_send {
            st.last_slider_send = Instant::now();
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetBrightness(brightness),
            });
        }
    } else if slider_hwnd == st.kelvin_slider {
        let step = SendMessageW(st.kelvin_slider, TBM_GETPOS, 0, 0) as i32;
        let kelvin = clamp_kelvin(MIN_KELVIN + (step.clamp(0, 80) as u16) * 50);
        st.current_mode = PresetMode::ColorTemp { kelvin };
        set_window_text(st.kelvin_label, &format!("Color Temp: {kelvin}K"));
        let (r, g, b) = kelvin_to_rgb(kelvin);
        st.set_swatch(hwnd, r, g, b);
        if should_send {
            st.last_slider_send = Instant::now();
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetColorTemp(kelvin),
            });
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
            let sel = SendMessageW(st.target_combo, CB_GETCURSEL, 0, 0);
            if sel <= 0 {
                st.selected_target = BulbTarget::All;
            } else if let Some(id) = st.bulb_ids.get((sel - 1) as usize) {
                st.selected_target = BulbTarget::Device(id.clone());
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
        IDC_CREDS_BTN if notify_code == BN_CLICKED => {
            PostMessageW(st.owner_hwnd, WM_APP_OPEN_CREDS, 0, 0);
        }
        IDC_ON_BTN if notify_code == BN_CLICKED => {
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetPower(true),
            });
        }
        IDC_OFF_BTN if notify_code == BN_CLICKED => {
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::SetPower(false),
            });
        }
        IDC_TOGGLE_BTN if notify_code == BN_CLICKED => {
            st.worker.send(AppCommand::ApplyAction {
                target: st.selected_target.clone(),
                action: BulbAction::Toggle,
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
            let sel = SendMessageW(st.preset_combo, CB_GETCURSEL, 0, 0);
            let snap = st.worker.snapshot();
            if let Some(preset) = usize::try_from(sel).ok().and_then(|i| snap.presets.get(i)) {
                st.worker.send(AppCommand::ApplyPreset {
                    target: st.selected_target.clone(),
                    preset: preset.clone(),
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
pub enum CredentialsOutcome {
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
pub fn show_credentials_dialog(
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
                    unsafe {
                        MessageBoxW(hwnd, msg.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
                    }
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
