// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small colour conversions used by the theme generator and by the colour
//! picker in the settings.

/// Parse `#RRGGBB`, `RRGGBB`, `#RGB` or `RGB` (case-insensitive, surrounding
/// whitespace ignored).
pub fn parse_hex(text: &str) -> Option<[u8; 3]> {
    let text = text.trim();
    let digits = text.strip_prefix('#').unwrap_or(text);
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let nibble = |index: usize| -> Option<u8> {
        u8::try_from(char::from(*digits.as_bytes().get(index)?).to_digit(16)?).ok()
    };
    match digits.len() {
        3 => {
            let (r, g, b) = (nibble(0)?, nibble(1)?, nibble(2)?);
            Some([r * 17, g * 17, b * 17])
        }
        6 => Some([
            nibble(0)? * 16 + nibble(1)?,
            nibble(2)? * 16 + nibble(3)?,
            nibble(4)? * 16 + nibble(5)?,
        ]),
        _ => None,
    }
}

/// Format as lowercase `#rrggbb`.
pub fn to_hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Hue in degrees `0..360`, saturation and value in `0..=1`, to sRGB.
/// Out-of-range inputs are wrapped (hue) or clamped.
pub fn hsv_to_rgb(hue: f64, saturation: f64, value: f64) -> [u8; 3] {
    let hue = if hue.is_finite() {
        hue.rem_euclid(360.0)
    } else {
        0.0
    };
    let saturation = clamp_unit(saturation);
    let value = clamp_unit(value);
    let chroma = value * saturation;
    let sector = hue / 60.0;
    let x = chroma * (1.0 - (sector.rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match sector as u8 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = value - chroma;
    let byte = |c: f64| ((c + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    [byte(r), byte(g), byte(b)]
}

/// sRGB to hue in degrees `0..360`, saturation and value in `0..=1`.
/// Greys report hue 0.
pub fn rgb_to_hsv([r, g, b]: [u8; 3]) -> (f64, f64, f64) {
    let (r, g, b) = (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / delta).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let saturation = if max == 0.0 { 0.0 } else { delta / max };
    (hue.rem_euclid(360.0), saturation, max)
}

fn clamp_unit(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing_accepts_the_usual_spellings() {
        assert_eq!(parse_hex("#6750F0"), Some([0x67, 0x50, 0xF0]));
        assert_eq!(parse_hex("6750f0"), Some([0x67, 0x50, 0xF0]));
        assert_eq!(parse_hex("  #fa0 "), Some([0xFF, 0xAA, 0x00]));
        assert_eq!(parse_hex("FA0"), Some([0xFF, 0xAA, 0x00]));
        for bad in [
            "",
            "#",
            "#12",
            "#12345",
            "#1234567",
            "#gggggg",
            "rgb(1,2,3)",
            "#12 456",
            "ééé",
        ] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hex_formatting_round_trips() {
        for rgb in [[0, 0, 0], [255, 255, 255], [0x67, 0x50, 0xF0], [1, 2, 3]] {
            assert_eq!(parse_hex(&to_hex(rgb)), Some(rgb));
        }
        assert_eq!(to_hex([0xAB, 0xCD, 0xEF]), "#abcdef");
    }

    #[test]
    fn hsv_primaries() {
        assert_eq!(hsv_to_rgb(0.0, 1.0, 1.0), [255, 0, 0]);
        assert_eq!(hsv_to_rgb(120.0, 1.0, 1.0), [0, 255, 0]);
        assert_eq!(hsv_to_rgb(240.0, 1.0, 1.0), [0, 0, 255]);
        assert_eq!(hsv_to_rgb(360.0, 1.0, 1.0), [255, 0, 0]);
        assert_eq!(hsv_to_rgb(-120.0, 1.0, 1.0), [0, 0, 255]);
        assert_eq!(hsv_to_rgb(77.0, 0.0, 1.0), [255, 255, 255]);
        assert_eq!(hsv_to_rgb(77.0, 1.0, 0.0), [0, 0, 0]);
        assert_eq!(hsv_to_rgb(f64::NAN, 2.0, -1.0), [0, 0, 0]);
    }

    #[test]
    fn hsv_round_trips_every_coarse_colour() {
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let rgb = [r as u8, g as u8, b as u8];
                    let (h, s, v) = rgb_to_hsv(rgb);
                    assert!(
                        (0.0..360.0).contains(&h)
                            && (0.0..=1.0).contains(&s)
                            && (0.0..=1.0).contains(&v)
                    );
                    assert_eq!(hsv_to_rgb(h, s, v), rgb);
                }
            }
        }
    }
}
