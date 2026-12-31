//! Filter › Other: Custom (5×5 convolution) and HSB/HSL.

use photosplice_color::ColorMode;
use photosplice_geom::Rect;

use crate::fxutil::{ncol, rgba, set_rgba, xy};
use crate::image::Image;
use crate::{Ctx, HsbModel};

/// Custom: `Σ kernel·pixel / scale + offset/255` per colour channel (alpha
/// kept). Kernels shorter than 25 entries are zero-padded.
pub(crate) fn custom(src: &Image, out: Rect, ctx: &Ctx, kernel: &[f32], scale: f32, offset: f32) -> Vec<f32> {
    let n = src.ch;
    let cc = ncol(ctx, n);
    let k: Vec<(i32, i32, f32)> =
        (0..25).filter_map(|i| kernel.get(i).copied().filter(|v| *v != 0.0).map(|v| (i as i32 % 5 - 2, i as i32 / 5 - 2, v))).collect();
    let s = if scale == 0.0 { 1.0 } else { scale };
    let off = offset / 255.0;
    let mut res = src.crop(out);
    if k.is_empty() {
        return res;
    }
    for (i, px) in res.chunks_exact_mut(n).enumerate() {
        let (x, y) = xy(out, i);
        for (c, v) in px.iter_mut().enumerate().take(cc) {
            let sum: f32 = k.iter().map(|&(dx, dy, w)| src.get(x + dx, y + dy, c) * w).sum();
            *v = sum / s + off;
        }
    }
    res
}

/// RGB → HSB (hue, saturation, brightness), all 0–1.
pub(crate) fn rgb_to_hsb(c: [f32; 3]) -> [f32; 3] {
    let (mx, mn) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
    let d = mx - mn;
    let h = hue(c, mx, d);
    [h, if mx > 0.0 { d / mx } else { 0.0 }, mx]
}

/// RGB → HSL, all 0–1.
pub(crate) fn rgb_to_hsl(c: [f32; 3]) -> [f32; 3] {
    let (mx, mn) = (c[0].max(c[1]).max(c[2]), c[0].min(c[1]).min(c[2]));
    let d = mx - mn;
    let l = (mx + mn) / 2.0;
    let s = if d <= 0.0 { 0.0 } else { d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-7) };
    [hue(c, mx, d), s.clamp(0.0, 1.0), l]
}

fn hue(c: [f32; 3], mx: f32, d: f32) -> f32 {
    if d <= 0.0 {
        return 0.0;
    }
    let h = if mx == c[0] {
        ((c[1] - c[2]) / d).rem_euclid(6.0)
    } else if mx == c[1] {
        (c[2] - c[0]) / d + 2.0
    } else {
        (c[0] - c[1]) / d + 4.0
    };
    h / 6.0
}

/// Chroma/min helper: RGB from hue, chroma and the value to add.
fn from_hcm(h: f32, chroma: f32, m: f32) -> [f32; 3] {
    let hp = h.rem_euclid(1.0) * 6.0;
    let x = chroma * (1.0 - (hp.rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match hp as i32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    [r + m, g + m, b + m]
}

pub(crate) fn hsb_to_rgb(c: [f32; 3]) -> [f32; 3] {
    let chroma = c[2] * c[1];
    from_hcm(c[0], chroma, c[2] - chroma)
}

pub(crate) fn hsl_to_rgb(c: [f32; 3]) -> [f32; 3] {
    let chroma = (1.0 - (2.0 * c[2] - 1.0).abs()) * c[1];
    from_hcm(c[0], chroma, c[2] - chroma / 2.0)
}

/// Hue as a channel value, as Reference's HSB/HSL stores it: a full turn is 256 levels, not 255
/// (pure blue encodes as 171, not 170; kit 102), so a hue past 255.5 levels wraps to 0.
fn hue_out(h: f32) -> f32 {
    let v = h * 256.0 / 255.0;
    if v * 255.0 >= 255.5 { 0.0 } else { v.clamp(0.0, 1.0) }
}

/// A hue channel read back: level 255 is 255/256 of a turn (red with a little blue), not red.
fn hue_in(v: f32) -> f32 {
    v * 255.0 / 256.0
}

/// HSB/HSL: reinterprets the three colour channels — encodes RGB as
/// H, S, B/L in the R, G, B channels, or decodes such channels back to RGB.
pub(crate) fn hsb_hsl(src: &Image, out: Rect, ctx: &Ctx, input: HsbModel, output: HsbModel) -> Vec<f32> {
    let n = src.ch;
    let mut res = src.crop(out);
    if input == output {
        return res;
    }
    let native = ctx.mode == ColorMode::Rgb;
    for px in res.chunks_exact_mut(n) {
        let c4 = if native { [px[0], px[1], px[2], 1.0] } else { rgba(ctx, px) };
        let c = [c4[0].clamp(0.0, 1.0), c4[1].clamp(0.0, 1.0), c4[2].clamp(0.0, 1.0)];
        let rgb = match input {
            HsbModel::Rgb => c,
            HsbModel::Hsb => hsb_to_rgb([hue_in(c[0]), c[1], c[2]]),
            HsbModel::Hsl => hsl_to_rgb([hue_in(c[0]), c[1], c[2]]),
        };
        let o = match output {
            HsbModel::Rgb => rgb,
            HsbModel::Hsb => rgb_to_hsb(rgb),
            HsbModel::Hsl => rgb_to_hsl(rgb),
        };
        let o = if output == HsbModel::Rgb { o } else { [hue_out(o[0]), o[1], o[2]] };
        if native {
            px[..3].copy_from_slice(&o);
        } else {
            set_rgba(ctx, px, [o[0], o[1], o[2], c4[3]]);
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsb_hsl_round_trip() {
        for c in [[0.2, 0.7, 0.4], [1.0, 0.0, 0.0], [0.5, 0.5, 0.5], [0.1, 0.2, 0.9], [0.9, 0.8, 0.05]] {
            let a = hsb_to_rgb(rgb_to_hsb(c));
            let b = hsl_to_rgb(rgb_to_hsl(c));
            for k in 0..3 {
                assert!((a[k] - c[k]).abs() < 1e-5 && (b[k] - c[k]).abs() < 1e-5, "{c:?} {a:?} {b:?}");
            }
        }
        assert_eq!(rgb_to_hsb([1.0, 0.0, 0.0]), [0.0, 1.0, 1.0]);
        let l = rgb_to_hsl([0.0, 0.0, 1.0]);
        assert!((l[0] - 2.0 / 3.0).abs() < 1e-6 && (l[2] - 0.5).abs() < 1e-6);
    }

    /// Reference's HSB/HSL on 8-bit patches (kit 102, Reference 2027): hue takes 256 levels a
    /// turn. Within one level of its output on these patches (its integer arithmetic leaves up to 3
    /// levels on a few others).
    #[test]
    fn hsb_hsl_matches_reference_levels() {
        let q = |v: f32| (v * 255.0).round() as i32;
        let near = |got: [f32; 3], want: [i32; 3], what: &str| {
            assert!(got.iter().zip(want).all(|(g, w)| (q(*g) - w).abs() <= 1), "{what}: {:?} vs {want:?}", got.map(q));
        };
        let px = |c: [i32; 3]| c.map(|v| v as f32 / 255.0);
        // RGB → HSB: blue's hue is 171 of 256.
        near([hue_out(rgb_to_hsb(px([0, 0, 255]))[0]), 1.0, 1.0], [171, 255, 255], "blue");
        let steel = rgb_to_hsb(px([30, 120, 200]));
        near([hue_out(steel[0]), steel[1], steel[2]], [148, 217, 200], "steel blue");
        // HSB → RGB: hue 255 is not quite red, and 128 is cyan's.
        let dec = |c: [i32; 3]| {
            let c = px(c);
            hsb_to_rgb([hue_in(c[0]), c[1], c[2]])
        };
        near(dec([255, 255, 255]), [255, 0, 7], "hue 255");
        near(dec([128, 128, 128]), [64, 128, 128], "hue 128");
        let dec_l = |c: [i32; 3]| {
            let c = px(c);
            hsl_to_rgb([hue_in(c[0]), c[1], c[2]])
        };
        near(dec_l([128, 128, 128]), [64, 192, 192], "HSL hue 128");
        // Hue just under a full turn wraps to 0.
        assert_eq!(hue_out(0.9995), 0.0);
    }
}
