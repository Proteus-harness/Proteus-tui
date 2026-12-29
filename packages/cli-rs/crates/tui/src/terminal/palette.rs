//! Derive the terminal ANSI palette and default colors from the session theme.

use opencode_ui::theme::{Theme, ThemeMode};
use opentui::style::Color;

pub fn osc(theme: &Theme, mode: ThemeMode, background: Color) -> Vec<u8> {
    let dark = mode == ThemeMode::Dark;
    let neutral = theme.neutral();
    let black = &neutral.0[if dark { 7 } else { 1 }];
    let white = &neutral.0[if dark { 1 } else { 7 }];
    let bright_white = &neutral.0[if dark { 0 } else { 8 }];
    let feedback = &theme.text.feedback;
    let [blue, magenta] = terminal_hues(theme, [hue(0.0, 0.0, 1.0), hue(1.0, 0.0, 1.0)]);
    let normal = [
        &feedback.error.base,
        &feedback.success.base,
        &feedback.warning.base,
        blue,
        magenta,
        &feedback.info.base,
        white,
    ];
    // `decrease` finds a color's hue step by reference, so the colors stay references into the theme.
    let colors = std::iter::once(*black)
        .chain(normal.iter().map(|color| **color))
        .chain([theme.text.muted])
        .chain(normal[..6].iter().map(|color| theme.decrease(color, 1)))
        .chain([*bright_white]);
    palette_bytes(colors, theme.text.base, background)
}

fn terminal_hues(theme: &Theme, targets: [f64; 2]) -> [&Color; 2] {
    nearest_hues(theme.hues().iter().map(|(_, scale)| &scale.0[3]), targets)
        .map(|color| color.unwrap_or_else(|| &theme.accent().0[3]))
}

/// Select both ANSI hues while converting each admitted color to OKLCH once.
fn nearest_hues<'a>(colors: impl Iterator<Item = &'a Color>, targets: [f64; 2]) -> [Option<&'a Color>; 2] {
    let mut nearest: [Option<(&Color, f64)>; 2] = [None; 2];
    for color in colors {
        if color.a == 0 {
            continue;
        }
        let unit = |channel: u8| f64::from(channel) / 255.0;
        let (chroma, angle) = oklch_of(unit(color.r), unit(color.g), unit(color.b));
        if chroma >= 0.03 {
            for (best, target) in nearest.iter_mut().zip(targets) {
                let distance = distance(angle, target);
                // Preserve the first equal distance and the original theme reference.
                if best.is_none_or(|(_, previous)| distance.total_cmp(&previous).is_lt()) {
                    *best = Some((color, distance));
                }
            }
        }
    }
    nearest.map(|best| best.and_then(|(color, distance)| (distance <= 30.0).then_some(color)))
}

fn distance(first: f64, second: f64) -> f64 {
    let difference = (first - second).abs();
    difference.min(360.0 - difference)
}

fn palette_bytes(colors: impl Iterator<Item = Color>, foreground: Color, background: Color) -> Vec<u8> {
    use std::io::Write as _;

    // The 16 palette entries and the two default colors total 274 bytes.
    let mut out = Vec::with_capacity(274);
    for (index, color) in colors.enumerate() {
        let _ = write!(out, "\x1b]4;{index};");
        append_hex(&mut out, color);
    }
    out.extend_from_slice(b"\x1b]10;");
    append_hex(&mut out, foreground);
    out.extend_from_slice(b"\x1b]11;");
    append_hex(&mut out, background);
    out
}

fn append_hex(out: &mut Vec<u8>, color: Color) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let high = |channel: u8| DIGITS[(channel >> 4) as usize];
    let low = |channel: u8| DIGITS[(channel & 0xf) as usize];
    out.extend_from_slice(&[
        b'#',
        high(color.r),
        low(color.r),
        high(color.g),
        low(color.g),
        high(color.b),
        low(color.b),
        b'\x1b',
        b'\\',
    ]);
}

fn hue(red: f64, green: f64, blue: f64) -> f64 {
    oklch_of(red, green, blue).1
}

fn oklch_of(red: f64, green: f64, blue: f64) -> (f64, f64) {
    let linear = |value: f64| {
        if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
    };
    let (red, green, blue) = (linear(red), linear(green), linear(blue));
    let l = (0.4122214708 * red + 0.5363325363 * green + 0.0514459929 * blue).cbrt();
    let m = (0.2119034982 * red + 0.6806995451 * green + 0.1073969566 * blue).cbrt();
    let s = (0.0883024619 * red + 0.2817188376 * green + 0.6299787005 * blue).cbrt();
    let a = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
    let b = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
    let angle = b.atan2(a).to_degrees();
    ((a * a + b * b).sqrt(), if angle < 0.0 { angle + 360.0 } else { angle })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_hues_keep_first_theme_references_and_independent_fallbacks() {
        let targets = [hue(0.0, 0.0, 1.0), hue(1.0, 0.0, 1.0)];
        let colors = [
            Color::rgba(0, 0, 255, 0),
            Color::rgb(0, 0, 255),
            Color::rgb(255, 0, 255),
            Color::rgb(0, 0, 255),
            Color::rgb(127, 127, 127),
        ];
        let [blue, magenta] = nearest_hues(colors.iter(), targets);
        assert!(std::ptr::eq(blue.unwrap(), &colors[1]));
        assert!(std::ptr::eq(magenta.unwrap(), &colors[2]));
        let [blue, magenta] = nearest_hues(colors[2..3].iter(), targets);
        assert!(blue.is_none());
        assert!(std::ptr::eq(magenta.unwrap(), &colors[2]));
        assert_eq!(nearest_hues(colors[4..].iter(), targets), [None, None]);
    }
}
