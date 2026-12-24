//! HDR Toning's Local Adaptation against Reference 2022, measured with scripted `hdrOptions`
//! (radius, threshold) on 16-bit synthetic scenes. The scripted threshold is in decades of
//! linear luminance; the dialog's Strength, which `HdrToning::strength` holds, is it × ln 10.

use super::*;

/// The window scene: a 0.21 wall with a 0.6 window (x 128..256, y 32..96), 384 x 128; about
/// 0.94 decades apart in linear light.
fn window() -> (Vec<[f32; 4]>, usize, usize) {
    let (w, h) = (384, 128);
    let px =
        (0..w * h).map(|i| if (128..256).contains(&(i % w)) && (32..96).contains(&(i / w)) { [0.6, 0.6, 0.6, 1.0] } else { [0.21, 0.21, 0.21, 1.0] }).collect();
    (px, w, h)
}

/// Row 64's grey at each `x`.
fn row(p: &HdrToning, xs: &[usize]) -> Vec<f32> {
    let (mut px, w, h) = window();
    hdr_toning(&mut px, w, h, p);
    xs.iter().map(|&x| px[64 * w + x][0]).collect()
}

fn strength(threshold: f32) -> f32 {
    threshold * std::f32::consts::LN_10
}

fn near(got: &[f32], want: &[f32], tol: f32, what: &str) {
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() <= tol, "{what}: {got:?}, Reference gives {want:?}");
    }
}

/// Reference stretches a narrow-range scene: the wall goes to 0.089, the window to 0.992, at
/// the factory settings and at threshold 0.5 (below the window's contrast, no glow).
#[test]
fn a_narrow_scene_is_stretched_without_glow_below_the_threshold() {
    let xs = [10, 100, 125, 127, 128, 130, 140, 192];
    near(&row(&HdrToning::default(), &xs), &[0.089, 0.089, 0.089, 0.089, 0.992, 0.992, 0.992, 0.992], 0.012, "factory");
    let p = HdrToning { strength: strength(0.5), ..HdrToning::default() };
    near(&row(&p, &xs), &[0.087, 0.087, 0.087, 0.087, 0.992, 0.992, 0.992, 0.992], 0.012, "threshold 0.5");
}

/// Past the window's contrast the edge glows as in Reference: the wall brightens toward the
/// window and the window darkens toward the wall, further with a larger Radius.
#[test]
fn an_edge_weaker_than_strength_glows() {
    let xs = [100, 118, 122, 125, 127, 128, 130, 140, 160];
    let p = HdrToning { strength: strength(1.5), ..HdrToning::default() };
    near(&row(&p, &xs), &[0.087, 0.09, 0.099, 0.113, 0.127, 0.758, 0.821, 0.984, 0.992], 0.04, "radius 16, threshold 1.5");
    let wide = HdrToning { radius: 32.0, ..p };
    near(&row(&wide, &xs), &[0.092, 0.103, 0.112, 0.122, 0.129, 0.75, 0.78, 0.913, 0.99], 0.04, "radius 32, threshold 1.5");
}

/// Strength is no compression: the darkest and brightest tones land alike from 0.1 to 4.
#[test]
fn strength_leaves_the_tonal_range_alone() {
    let xs = [10, 192];
    let lo = row(&HdrToning { strength: 0.1, ..HdrToning::default() }, &xs);
    let hi = row(&HdrToning { strength: 4.0, ..HdrToning::default() }, &xs);
    near(&lo, &hi, 0.01, "strength 0.1 vs 4");
}
