//! Procedural 32x32 anti-aliased lightbulb tray icons built via Win32 GDI.
//!
//! Eliminates external `.ico` toolchains while providing a clear visual cue
//! in the taskbar (warm amber when any bulb is ON, muted slate when OFF).

use std::ptr;

use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

/// Creates a crisp 32x32 32-bit BGRA lightbulb `HICON`.
///
/// Caller owns the returned `HICON` and must call `DestroyIcon` on shutdown.
pub fn create_bulb_icon(lit: bool) -> HICON {
    const SIZE: usize = 32;
    let mut pixels = vec![0u8; SIZE * SIZE * 4]; // BGRA premultiplied-friendly alpha

    let (fill_r, fill_g, fill_b) = if lit {
        (255u8, 196u8, 54u8)
    } else {
        (138u8, 146u8, 158u8)
    };
    let (rim_r, rim_g, rim_b) = if lit {
        (204u8, 122u8, 0u8)
    } else {
        (78u8, 84u8, 94u8)
    };
    let (base_r, base_g, base_b) = (64u8, 70u8, 78u8);

    let cx = 15.5_f32;
    let cy = 12.2_f32;
    let radius = 9.2_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32;
            let fy = y as f32;
            let dx = fx - cx;
            let dy = fy - cy;
            let dist = (dx * dx + dy * dy).sqrt();

            let mut out = (0u8, 0u8, 0u8, 0u8); // (r, g, b, a)

            // Main glass bulb globe
            if dist <= radius + 0.6 {
                let alpha = ((radius + 0.6 - dist).clamp(0.0, 1.0) * 255.0) as u8;
                if dist >= radius - 1.4 {
                    out = (rim_r, rim_g, rim_b, alpha);
                } else {
                    // Subtle top-left specular highlight when lit
                    let hi = if lit && dx < -1.5 && dy < -1.5 && dist < radius - 3.0 {
                        40u8
                    } else {
                        0u8
                    };
                    out = (
                        fill_r.saturating_add(hi),
                        fill_g.saturating_add(hi),
                        fill_b.saturating_add(hi),
                        alpha,
                    );
                }
            }

            // Tapered neck connecting globe to screw base (y: 19..24)
            if (19..=23).contains(&y) {
                let half_w = 5.4 - (fy - 19.0) * 0.25;
                if dx.abs() <= half_w {
                    if dx.abs() >= half_w - 1.3 {
                        out = (rim_r, rim_g, rim_b, 255);
                    } else {
                        out = (fill_r, fill_g, fill_b, 255);
                    }
                }
            }

            // Metal screw cap base (y: 24..29)
            if (24..=28).contains(&y) {
                let half_w = if y == 28 { 3.2 } else { 4.3 };
                if dx.abs() <= half_w {
                    let stripe = if y == 25 || y == 27 { 24u8 } else { 0u8 };
                    out = (
                        base_r.saturating_add(stripe),
                        base_g.saturating_add(stripe),
                        base_b.saturating_add(stripe),
                        255,
                    );
                }
            }

            // Small rays around bulb when lit
            if lit && out.3 == 0 && dist > radius + 2.2 && dist < radius + 4.4 && fy < 21.0 {
                let angle = dy.atan2(dx);
                let sector =
                    (angle * 4.0 / std::f32::consts::PI).round() * (std::f32::consts::PI / 4.0);
                if (angle - sector).abs() < 0.085 {
                    out = (255, 212, 82, 220);
                }
            }

            let idx = (y * SIZE + x) * 4;
            pixels[idx] = out.2; // B
            pixels[idx + 1] = out.1; // G
            pixels[idx + 2] = out.0; // R
            pixels[idx + 3] = out.3; // A
        }
    }

    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE as i32,
                biHeight: -(SIZE as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [std::mem::zeroed()],
        };

        let hdc = GetDC(ptr::null_mut());
        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hbm_color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        ReleaseDC(ptr::null_mut(), hdc);

        if hbm_color.is_null() || bits.is_null() {
            if !hbm_color.is_null() {
                DeleteObject(hbm_color);
            }
            return ptr::null_mut();
        }

        ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());

        // Monochrome mask (all zeros — alpha channel drives transparency).
        let mask_bytes = [0u8; (SIZE / 8) * SIZE];
        let hbm_mask = CreateBitmap(SIZE as i32, SIZE as i32, 1, 1, mask_bytes.as_ptr().cast());

        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };

        let icon = CreateIconIndirect(&info);
        DeleteObject(hbm_color);
        if !hbm_mask.is_null() {
            DeleteObject(hbm_mask);
        }
        icon
    }
}
