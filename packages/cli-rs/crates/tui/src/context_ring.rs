//! Shared raster for the host's virtual placement and the footer's direct PNG.

use opencode_plugin::abi::Rgba;

/// The context ring at `percent` in a `width` × `height` cell, as RGBA: a thick ring centred in the
/// cell whose arc from 12 o'clock, clockwise, is `color` and whose rest is a faint track of it, anti-aliased by 5×5
/// samples. Keep straight alpha for a transparent cell; otherwise blend onto the opaque page.
pub(crate) fn raster(width: u16, height: u16, color: Rgba, page: Option<Rgba>, percent: i64) -> Vec<u8> {
    const SAMPLES: u16 = 5;
    /// The track's share of the arc's opacity.
    const TRACK: f64 = 0.28;
    let (w, h) = (f64::from(width), f64::from(height));
    let outer = w.min(h) * 0.47;
    let inner = outer - (outer * 0.36).max(1.6);
    let (cx, cy) = (w / 2.0, h / 2.0);
    let percent = percent.clamp(0, 100);
    let sweep = percent as f64 / 100.0 * std::f64::consts::TAU;
    let constant = match percent {
        0 => Some(TRACK),
        100 => Some(1.0),
        _ => None,
    };
    // Every sample lives inside its pixel. Pixels beyond the outer ring's bounds have zero coverage.
    let bounds = |center: f64| (center - outer).floor() as u16..(center + outer).ceil() as u16;
    let (cols, rows) = (bounds(cx), bounds(cy));
    // The coordinate rectangle contains all 25 samples. Its nearest and
    // farthest points bound their distances, so an empty pixel needs no sample loop.
    let extent = |pixel: u16, center: f64| {
        let first = f64::from(pixel) + 0.5 / f64::from(SAMPLES) - center;
        let last = f64::from(pixel) + (f64::from(SAMPLES - 1) + 0.5) / f64::from(SAMPLES) - center;
        let near = if first <= 0.0 && last >= 0.0 { 0.0 } else { first.abs().min(last.abs()) };
        (near, first.abs().max(last.abs()))
    };
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for y in 0..height {
        let (near_y, far_y) = extent(y, cy);
        for x in 0..width {
            let mut cover = 0.0;
            if rows.contains(&y) && cols.contains(&x) && {
                let (near_x, far_x) = extent(x, cx);
                near_x.hypot(near_y) <= outer && far_x.hypot(far_y) > inner
            } {
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let dx = f64::from(x) + (f64::from(sx) + 0.5) / f64::from(SAMPLES) - cx;
                        let dy = f64::from(y) + (f64::from(sy) + 0.5) / f64::from(SAMPLES) - cy;
                        let distance = dx.hypot(dy);
                        if distance > outer || distance <= inner {
                            continue;
                        }
                        cover += constant.unwrap_or_else(|| if sample_in_sweep(dx, dy, sweep) { 1.0 } else { TRACK });
                    }
                }
            }
            let alpha = (f64::from(color.a) * cover / f64::from(SAMPLES * SAMPLES)).round() as u8;
            rgba.extend(if let Some(page) = page {
                let alpha = u32::from(alpha);
                let mix = |fg: u8, bg: u8| ((u32::from(fg) * alpha + u32::from(bg) * (255 - alpha)) / 255) as u8;
                [mix(color.r, page.r), mix(color.g, page.g), mix(color.b, page.b), 255]
            } else {
                [color.r, color.g, color.b, alpha]
            });
        }
    }
    rgba
}

/// The 5×5 cell samples are bounded pixel coordinates, with each nonzero component
/// at least about 0.1 pixels from the axis. In particular, a negative dx cannot
/// round its angle to negative zero. The axes still use atan2, including signed zero.
fn sample_in_sweep(dx: f64, dy: f64, sweep: f64) -> bool {
    use std::f64::consts::{PI, TAU};

    // In screen coordinates the right half is in [0, π], the left in [π, 2π).
    if sweep <= PI {
        if dx < 0.0 {
            return false;
        }
    } else if dx > 0.0 {
        return true;
    }

    // atan2 already returns an angle in [-π, π]. Its remainder by 2π is the angle
    // itself; only a negative result needs one turn added.
    let angle = dx.atan2(-dy);
    let angle = if angle < 0.0 { angle + TAU } else { angle };
    angle < sweep
}

#[cfg(test)]
mod tests {
    use super::sample_in_sweep;

    #[test]
    fn context_ring_preserves_the_angle_and_signed_zeros() {
        let coords: [f64; 13] = [-32767.5, -255.3, -1.5, -0.9, -0.3, -0.1, -0.0, 0.0, 0.1, 0.3, 1.5, 255.3, 32767.5];
        for dx in coords {
            for dy in coords {
                let old = dx.atan2(-dy).rem_euclid(std::f64::consts::TAU);
                for percent in 0..=100 {
                    let sweep = f64::from(percent) / 100.0 * std::f64::consts::TAU;
                    assert_eq!(sample_in_sweep(dx, dy, sweep), old < sweep, "{dx:?} {dy:?} {percent}");
                }
            }
        }
    }
}
