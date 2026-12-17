//! Color space conversions and Tapo L530E parameter clamping.
//!
//! Tapo L530E hardware constraints:
//! - Brightness: `1..=100`
//! - Color temperature: `2500..=6500` K
//! - Hue: `0..=360`
//! - Saturation: `1..=100` (0 is rejected by firmware; grayscale maps to neutral white)

pub const MIN_BRIGHTNESS: u8 = 1;
pub const MAX_BRIGHTNESS: u8 = 100;
pub const MIN_KELVIN: u16 = 2500;
pub const MAX_KELVIN: u16 = 6500;
pub const NEUTRAL_WHITE_KELVIN: u16 = 4000;
pub const MAX_HUE: u16 = 360;
pub const MIN_SATURATION: u8 = 1;
pub const MAX_SATURATION: u8 = 100;

/// Target color setting compatible with Tapo L530E firmware constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorTarget {
    /// Hue (`0..=360`) and saturation (`1..=100`).
    HueSat { hue: u16, saturation: u8 },
    /// Color temperature in Kelvin (`2500..=6500`).
    ColorTemp(u16),
}

#[inline]
pub fn clamp_brightness(value: u8) -> u8 {
    value.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
}

#[inline]
pub fn clamp_kelvin(kelvin: u16) -> u16 {
    kelvin.clamp(MIN_KELVIN, MAX_KELVIN)
}

#[inline]
pub fn clamp_hue_sat(hue: u16, saturation: u8) -> (u16, u8) {
    (
        hue.min(MAX_HUE),
        saturation.clamp(MIN_SATURATION, MAX_SATURATION),
    )
}

/// Converts an sRGB triplet to a Tapo L530E color target.
///
/// Pure white / grayscale colors (`saturation == 0`) are mapped to a neutral
/// white color temperature (`4000K`) because Tapo bulbs reject `saturation == 0`
/// in `hue_saturation` commands.
pub fn rgb_to_tapo_color(r: u8, g: u8, b: u8) -> ColorTarget {
    let rf = f64::from(r) / 255.0;
    let gf = f64::from(g) / 255.0;
    let bf = f64::from(b) / 255.0;

    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    if max <= f64::EPSILON || delta <= 1e-6 {
        return ColorTarget::ColorTemp(NEUTRAL_WHITE_KELVIN);
    }

    let sat_pct = ((delta / max) * 100.0).round() as u8;
    if sat_pct == 0 {
        return ColorTarget::ColorTemp(NEUTRAL_WHITE_KELVIN);
    }

    let mut hue_deg = if (max - rf).abs() <= f64::EPSILON {
        60.0 * (((gf - bf) / delta) % 6.0)
    } else if (max - gf).abs() <= f64::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };

    if hue_deg < 0.0 {
        hue_deg += 360.0;
    }

    let hue = (hue_deg.round() as u16).min(MAX_HUE);
    let saturation = sat_pct.clamp(MIN_SATURATION, MAX_SATURATION);
    ColorTarget::HueSat { hue, saturation }
}

/// Converts Tapo hue (`0..=360`) and saturation (`0..=100`) at full value to sRGB
/// for UI color swatches.
pub fn tapo_hs_to_rgb(hue: u16, saturation: u8) -> (u8, u8, u8) {
    let h = f64::from(hue % 360);
    let s = f64::from(saturation.min(MAX_SATURATION)) / 100.0;
    let c = s; // V = 1.0
    let x = c * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let m = 1.0 - c;

    let (r1, g1, b1) = match h {
        h if h < 60.0 => (c, x, 0.0),
        h if h < 120.0 => (x, c, 0.0),
        h if h < 180.0 => (0.0, c, x),
        h if h < 240.0 => (0.0, x, c),
        h if h < 300.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };

    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// Approximates a color temperature (`2500..=6500` K) as an sRGB color swatch
/// using Tanner Helland's blackbody curve approximation.
pub fn kelvin_to_rgb(kelvin: u16) -> (u8, u8, u8) {
    let temp = f64::from(clamp_kelvin(kelvin)) / 100.0;

    let r = if temp <= 66.0 {
        255.0
    } else {
        329.698_727_446 * (temp - 60.0).powf(-0.133_204_759_2)
    };

    let g = if temp <= 66.0 {
        99.470_802_586_1 * temp.ln() - 161.119_568_166_1
    } else {
        288.122_169_528_3 * (temp - 60.0).powf(-0.075_514_849_2)
    };

    let b = if temp >= 66.0 {
        255.0
    } else if temp <= 19.0 {
        0.0
    } else {
        138.517_731_223_1 * (temp - 10.0).ln() - 305.044_792_730_7
    };

    (
        r.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        b.round().clamp(0.0, 255.0) as u8,
    )
}

/// Packs `(r, g, b)` into a Win32 `COLORREF` (`0x00BBGGRR`).
#[inline]
pub const fn rgb_to_colorref(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

/// Unpacks a Win32 `COLORREF` (`0x00BBGGRR`) into `(r, g, b)`.
#[inline]
pub const fn colorref_to_rgb(colorref: u32) -> (u8, u8, u8) {
    (
        (colorref & 0xFF) as u8,
        ((colorref >> 8) & 0xFF) as u8,
        ((colorref >> 16) & 0xFF) as u8,
    )
}

/// Parses `#RRGGBB` or `RRGGBB` (case-insensitive, surrounding whitespace ignored).
pub fn parse_hex_rgb(input: &str) -> Option<(u8, u8, u8)> {
    let trimmed = input.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

/// Formats `(r, g, b)` as `#RRGGBB`.
pub fn format_hex_rgb(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_primaries_convert_cleanly() {
        assert_eq!(
            rgb_to_tapo_color(255, 0, 0),
            ColorTarget::HueSat {
                hue: 0,
                saturation: 100
            }
        );
        assert_eq!(
            rgb_to_tapo_color(0, 255, 0),
            ColorTarget::HueSat {
                hue: 120,
                saturation: 100
            }
        );
        assert_eq!(
            rgb_to_tapo_color(0, 0, 255),
            ColorTarget::HueSat {
                hue: 240,
                saturation: 100
            }
        );
        assert_eq!(
            rgb_to_tapo_color(0, 255, 255),
            ColorTarget::HueSat {
                hue: 180,
                saturation: 100
            }
        );
    }

    #[test]
    fn grayscale_maps_to_neutral_white_kelvin() {
        assert_eq!(
            rgb_to_tapo_color(255, 255, 255),
            ColorTarget::ColorTemp(NEUTRAL_WHITE_KELVIN)
        );
        assert_eq!(
            rgb_to_tapo_color(128, 128, 128),
            ColorTarget::ColorTemp(NEUTRAL_WHITE_KELVIN)
        );
        assert_eq!(
            rgb_to_tapo_color(0, 0, 0),
            ColorTarget::ColorTemp(NEUTRAL_WHITE_KELVIN)
        );
    }

    #[test]
    fn hs_to_rgb_roundtrips_saturated_colors() {
        for (h, s) in [
            (0, 100),
            (60, 100),
            (120, 100),
            (195, 100),
            (270, 75),
            (330, 50),
        ] {
            let (r, g, b) = tapo_hs_to_rgb(h, s);
            match rgb_to_tapo_color(r, g, b) {
                ColorTarget::HueSat { hue, saturation } => {
                    assert!(
                        (hue as i32 - h as i32).abs() <= 2,
                        "hue mismatch: {hue} vs {h}"
                    );
                    assert!(
                        (saturation as i32 - s as i32).abs() <= 2,
                        "sat mismatch: {saturation} vs {s}"
                    );
                }
                other => panic!("expected HueSat, got {other:?}"),
            }
        }
    }

    #[test]
    fn kelvin_swatch_is_warmer_at_2500k_than_6500k() {
        let (r_warm, _, b_warm) = kelvin_to_rgb(2500);
        let (r_cool, _, b_cool) = kelvin_to_rgb(6500);
        assert_eq!(r_warm, 255);
        assert!(b_warm < b_cool);
        assert_eq!(r_cool, 255);
        assert!(b_cool > 240);
    }

    #[test]
    fn colorref_roundtrip() {
        let cr = rgb_to_colorref(0x12, 0x34, 0x56);
        assert_eq!(cr, 0x0056_3412);
        assert_eq!(colorref_to_rgb(cr), (0x12, 0x34, 0x56));
    }

    #[test]
    fn hex_parsing_and_formatting() {
        assert_eq!(parse_hex_rgb("#ff800a"), Some((255, 128, 10)));
        assert_eq!(parse_hex_rgb("  00AAff "), Some((0, 170, 255)));
        assert_eq!(parse_hex_rgb("#FFF"), None);
        assert_eq!(parse_hex_rgb("nothex"), None);
        assert_eq!(parse_hex_rgb("#12345g"), None);
        assert_eq!(format_hex_rgb(10, 170, 255), "#0AAAFF");
    }

    #[test]
    fn clamping_enforces_tapo_bounds() {
        assert_eq!(clamp_brightness(0), 1);
        assert_eq!(clamp_brightness(200), 100);
        assert_eq!(clamp_kelvin(1000), 2500);
        assert_eq!(clamp_kelvin(9000), 6500);
        assert_eq!(clamp_hue_sat(400, 0), (360, 1));
        assert_eq!(clamp_hue_sat(180, 150), (180, 100));
    }
}
