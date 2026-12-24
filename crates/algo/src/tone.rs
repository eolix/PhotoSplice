//! Destructive tone and colour adjustments that need more than a per-pixel formula:
//! Shadows/Highlights, Replace Color, Match Color and HDR Toning (Image › Adjustments).
//!
//! All work on straight (non-premultiplied) RGBA buffers in 0..=1, row-major `w × h`, so callers
//! convert any colour model / bit depth to RGBA first (as `Image › Adjustments` does for the
//! per-pixel adjustments). Formulas are documented approximations of Photoshop's behaviour,
//! derived from its manual and observation, not from its implementation; Shadows/Highlights is
//! measured on Photoshop (see [`shadows_highlights`]).

use photosplice_color::convert::{lab_to_srgb, srgb_to_lab};
use serde::{Deserialize, Serialize};

use crate::fxutil::gauss_blur_n;
use crate::other2::{hsl_to_rgb, rgb_to_hsl};
use crate::photo_util::{linear_to_srgb, par_map, par_rows, par_rows2, srgb_to_linear};

fn luma(c: [f32; 3]) -> f32 {
    0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2]
}

/// Image › Adjustments › Shadows/Highlights parameters (Photoshop's dialog, percentages as 0..=100).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShadowsHighlights {
    pub shadow_amount: f32,
    pub shadow_tone: f32,
    pub shadow_radius: f32,
    pub highlight_amount: f32,
    pub highlight_tone: f32,
    pub highlight_radius: f32,
    /// Colour (saturation) correction in -100..=100, applied where tones were changed.
    pub color: f32,
    /// Midtone contrast in -100..=100.
    pub midtone: f32,
    /// Percent of pixels clipped to black / white (0..=50).
    pub black_clip: f32,
    pub white_clip: f32,
}

impl Default for ShadowsHighlights {
    fn default() -> Self {
        ShadowsHighlights {
            shadow_amount: 35.0,
            shadow_tone: 50.0,
            shadow_radius: 30.0,
            highlight_amount: 0.0,
            highlight_tone: 50.0,
            highlight_radius: 30.0,
            color: 20.0,
            midtone: 0.0,
            black_clip: 0.01,
            white_clip: 0.01,
        }
    }
}

mod shadows_highlights;
pub use shadows_highlights::shadows_highlights;

/// Image › Adjustments › Replace Color: Color Range-style selection (fuzziness in 0..=200 levels)
/// around `color`, then a hue (±180°), saturation and lightness (±100) shift weighted by it.
/// Returns the selection mask (what the dialog previews).
pub fn replace_color(px: &mut [[f32; 4]], color: [f32; 3], fuzziness: f32, hue: f32, saturation: f32, lightness: f32) -> Vec<f32> {
    let mask = crate::selection::color_range(px, color, fuzziness);
    replace_color_masked(px, &mask, hue, saturation, lightness);
    mask
}

/// Replace Color's hue, saturation and lightness shift, applied to each pixel as far as `mask`
/// (`0..=1`, one per pixel: the colour match, localized or not) covers it.
pub fn replace_color_masked(px: &mut [[f32; 4]], mask: &[f32], hue: f32, saturation: f32, lightness: f32) {
    for (q, &k) in px.iter_mut().zip(mask) {
        if k <= 0.0 {
            continue;
        }
        let c = [q[0], q[1], q[2]];
        let [hh, ss, ll] = rgb_to_hsl(c);
        let s = if saturation >= 0.0 { ss + (1.0 - ss) * saturation / 100.0 } else { ss * (1.0 + saturation / 100.0) };
        let l = if lightness >= 0.0 { ll + (1.0 - ll) * lightness / 100.0 } else { ll * (1.0 + lightness / 100.0) };
        let o = hsl_to_rgb([(hh + hue / 360.0).rem_euclid(1.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0)]);
        for i in 0..3 {
            q[i] = (c[i] + (o[i] - c[i]) * k).clamp(0.0, 1.0);
        }
    }
}

/// Lab mean and standard deviation of the opaque pixels, `[L, a, b]` each.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabStats {
    pub mean: [f32; 3],
    pub std: [f32; 3],
}

/// Statistics for Match Color (pixels weighted by alpha × optional mask).
pub fn lab_stats(px: &[[f32; 4]], mask: Option<&[f32]>) -> Option<LabStats> {
    let mut sum = [0.0f64; 3];
    let mut sq = [0.0f64; 3];
    let mut wsum = 0.0f64;
    for (i, q) in px.iter().enumerate() {
        let w = f64::from(q[3] * mask.map_or(1.0, |m| m.get(i).copied().unwrap_or(0.0)));
        if w <= 0.0 {
            continue;
        }
        let lab = srgb_to_lab([q[0], q[1], q[2]]);
        for k in 0..3 {
            sum[k] += w * f64::from(lab[k]);
            sq[k] += w * f64::from(lab[k]) * f64::from(lab[k]);
        }
        wsum += w;
    }
    if wsum <= 0.0 {
        return None;
    }
    let mean: [f32; 3] = std::array::from_fn(|k| (sum[k] / wsum) as f32);
    let std = std::array::from_fn(|k| ((sq[k] / wsum - (sum[k] / wsum).powi(2)).max(0.0).sqrt()) as f32);
    Some(LabStats { mean, std })
}

/// Image › Adjustments › Match Color options (Photoshop ranges).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MatchColor {
    /// 1..=200 (100 = matched luminance).
    pub luminance: f32,
    /// Color intensity 1..=200 (100 = matched chroma; 1 ≈ gray).
    pub intensity: f32,
    /// 0..=100: blend back toward the original.
    pub fade: f32,
    /// Remove the colour cast (target a/b means → 0).
    pub neutralize: bool,
}

impl Default for MatchColor {
    fn default() -> Self {
        MatchColor { luminance: 100.0, intensity: 100.0, fade: 0.0, neutralize: false }
    }
}

/// Reinhard-style colour transfer in Lab: shift and scale each channel of `px` (statistics
/// `target`) toward `source`'s statistics; with no source only Neutralize / intensity / luminance
/// act on the image's own statistics.
pub fn match_color(px: &mut [[f32; 4]], target: &LabStats, source: Option<&LabStats>, o: &MatchColor) {
    let src = source.copied().unwrap_or(*target);
    let lum = o.luminance / 100.0;
    let inten = o.intensity / 100.0;
    let fade = (o.fade / 100.0).clamp(0.0, 1.0);
    let scale = |k: usize| {
        if target.std[k] > 1e-4 { src.std[k] / target.std[k] } else { 1.0 }
    };
    let mut dst_mean = src.mean;
    if o.neutralize {
        dst_mean[1] = 0.0;
        dst_mean[2] = 0.0;
    }
    for q in px.iter_mut().filter(|q| q[3] > 0.0) {
        let c = [q[0], q[1], q[2]];
        let lab = srgb_to_lab(c);
        let l = ((lab[0] - target.mean[0]) * scale(0) + dst_mean[0]) * lum;
        let a = ((lab[1] - target.mean[1]) * scale(1) + dst_mean[1]) * inten;
        let b = ((lab[2] - target.mean[2]) * scale(2) + dst_mean[2]) * inten;
        let o = lab_to_srgb([l.clamp(0.0, 100.0), a, b]);
        for i in 0..3 {
            q[i] = (o[i] + (c[i] - o[i]) * fade).clamp(0.0, 1.0);
        }
    }
}

/// Image › Adjustments › HDR Toning ("Local Adaptation" method) parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HdrToning {
    /// Edge glow radius in px (1..=500).
    pub radius: f32,
    /// Edge glow strength 0.1..=4 (as Reference's dialog shows it): the luminance contrast, in
    /// natural-log units, the base blur smooths across. A scripted `threshold` is this / ln 10.
    pub strength: f32,
    /// 0.01..=9.99 (1 = neutral; lower = more contrast).
    pub gamma: f32,
    /// -5..=5 stops.
    pub exposure: f32,
    /// -100..=300 %.
    pub detail: f32,
    /// Accepted, and has no effect: Reference's Shadow changed neither measured document, and
    /// what it does on high-dynamic-range data isn't measured yet (#14724).
    pub shadow: f32,
    pub highlight: f32,
    /// -100..=100.
    pub vibrance: f32,
    pub saturation: f32,
    /// Toning curve on luminance, (input, output) in 0..=1; empty = identity.
    pub curve: Vec<(f32, f32)>,
}

impl Default for HdrToning {
    fn default() -> Self {
        HdrToning {
            // Reference's factory Local Adaptation: what a scripted call leaves out takes (radius
            // 16, threshold 0.23 at every document size), the dialog's Default (Radius 16 px,
            // Strength 0.52). The scripted threshold is in decades and the dialog's Strength in
            // natural-log units of luminance contrast: Strength = threshold × ln 10, so 0.23 is
            // 0.5296, the value Reference's Monochromatic preset keeps.
            radius: 16.0,
            strength: 0.5296,
            gamma: 1.0,
            exposure: 0.0,
            detail: 30.0,
            shadow: 0.0,
            highlight: 0.0,
            vibrance: 0.0,
            saturation: 20.0,
            curve: Vec::new(),
        }
    }
}

fn curve_eval(pts: &[(f32, f32)], x: f32) -> f32 {
    if pts.len() < 2 {
        return x;
    }
    if x <= pts[0].0 {
        return pts[0].1;
    }
    for w in pts.windows(2) {
        if x <= w[1].0 {
            let span = (w[1].0 - w[0].0).max(1e-6);
            return w[0].1 + (w[1].1 - w[0].1) * (x - w[0].0) / span;
        }
    }
    pts[pts.len() - 1].1
}

/// HDR Toning's Highlight on the tone-mapped luminance (#14724): `l + c·l³`, so -100 compresses
/// the highlights and +100 lifts them (the sign used to be the other way round). +100 is c = 0.5.
/// -100 is c = -1/3, the strongest darkening whose slope stays at or above 0 up to white, so a
/// brighter input never comes out darker: the bare cubic at c = -0.5 turned back down past 0.82
/// and went black past 1.41. White comes out at 2/3, near Reference's 253 → 156. A darkening
/// holds its peak past the turning point 1/√(-3c), which is 1.0 at -100 and further out for milder
/// settings, so a high-dynamic-range value above 1.0 still maps below white while it can.
#[derive(Clone, Copy)]
pub(crate) struct HdrHighlight {
    c: f64,
    knee: f64,
}

impl HdrHighlight {
    pub(crate) fn new(highlight: f32) -> Self {
        let h = f64::from(highlight);
        let c = if h < 0.0 { h / 300.0 } else { h / 200.0 };
        Self { c, knee: if c < 0.0 { (-1.0 / (3.0 * c)).sqrt() } else { f64::INFINITY } }
    }

    pub(crate) fn apply(self, l: f64) -> f64 {
        if self.c == 0.0 || l.is_nan() {
            return l;
        }
        let l = l.min(self.knee);
        l + self.c * l.powi(3)
    }
}

/// Local adaptation tone mapping (Durand–Dorsey base/detail split in the log of linear-light
/// luminance), as Reference's Local Adaptation behaves on its 32-bit data: the base layer is an
/// edge-preserving blur of the log luminance ([`edge_aware_base`]: Radius sets its reach,
/// Strength the contrast it smooths across), and the base's whole range, darkest to brightest,
/// is mapped to a fixed 2.07 decades ending just under white, so a wide-range image is
/// compressed and a flat one stretched (#14723); the detail (log luminance less the base,
/// boosted by `detail`) is kept, so across an edge weaker than Strength the sides glow as in
/// Reference and across a stronger one they stay apart; then exposure, gamma, the highlight
/// curve, the toning curve, and vibrance/saturation, the colour keeping its linear proportions.
/// Like Reference the result is a flattened, low-dynamic-range image.
///
/// Measured on Reference 2022 with scripted `hdrOptions` on two 16-bit synthetic scenes
/// (temp kit `psd-verify-hdr-toning`): Strength 0.1 and 4 tone the same wall alike (0.341 and
/// 0.336), so Strength is no compression; a 0.94-decade window glows from threshold 1 (Strength
/// 2.3) on and not at 0.5, a 2.38-decade one only past 2.25, so Strength is the edge threshold in
/// natural-log units (the scripted threshold × ln 10); the glow reaches about Radius / 4 px to
/// half its depth. The factory settings match Reference to a mean 0.019 (full-range scene) and
/// 0.0003 (window scene) per channel, the glowing window (threshold 1.5) to 0.003.
pub fn hdr_toning(px: &mut [[f32; 4]], w: usize, h: usize, p: &HdrToning) {
    local_adaptation(px, w, h, p, Anchor::White);
}

/// Merge to HDR Pro's Local Adaptation until the merge moves to Reference's radiance and
/// [`hdr_toning`] (#14023, #14021): the base is compressed toward its mean, which stays put, and
/// the detail is not compressed. On today's merge radiance this is closer to Reference than the
/// white-anchored map (#14723).
pub(crate) fn hdr_toning_mean_anchored(px: &mut [[f32; 4]], w: usize, h: usize, p: &HdrToning) {
    local_adaptation(px, w, h, p, Anchor::Mean);
}

/// The log range (natural log of linear luminance) Local Adaptation maps the base's range to,
/// whatever the Strength: Reference takes a 0.94-decade window scene and the full-range scene
/// both to 2.07 decades between their darkest and brightest base (measured).
const OUTPUT_SPAN: f32 = 4.76;
/// The floor of the log luminance in linear light (fitted: a black pixel sets the darkest base
/// of the full-range scene).
const BLACK: f32 = 1e-5;
/// Where the brightest base lands in linear light: both measured scenes give 0.992 (8-bit 253).
const WHITE_LOG: f32 = -0.018;
/// The most a nearly flat image's range is stretched.
const MAX_STRETCH: f32 = 20.0;

/// The base blur's spatial sigma per px of Radius (Reference's halo reaches about Radius / 4 px
/// to half its depth).
const RADIUS_SIGMA: f32 = 0.35;

/// Most range levels [`edge_aware_base`] blurs; a finer threshold than the span allows is
/// widened to the level spacing.
const MAX_LEVELS: usize = 24;
/// Range levels [`edge_aware_base`] blurs at once: bounds the memory of the reduced buffers.
const LEVEL_BATCH: usize = 8;

/// An edge-preserving blur of `f` (log luminance), guided by `g` (log linear luminance): a
/// bilateral filter with a Gaussian of `sigma` px in space and a range kernel
/// `max(0, 1 - (d / threshold)²)` that ignores neighbours more than `threshold` (natural-log
/// units) away, so an edge stronger than the threshold keeps its sides apart (no halo). Computed
/// the piecewise-linear way (Durand & Dorsey 2002): a normalised blur per range level, on a
/// grid reduced for wide sigmas, interpolated at each pixel's own guide value.
fn edge_aware_base(f: &[f32], g: &[f32], w: usize, h: usize, sigma: f32, threshold: f32) -> Vec<f32> {
    let n = w.saturating_mul(h);
    // Below half a pixel a Gaussian leaves the picture as it is (the box blur's smallest pass
    // would blur more than asked, so a reduced preview would glow more than the result).
    if n == 0 || f.len() < n || g.len() < n || sigma < 0.5 {
        return f.to_vec();
    }
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    let (lo, hi) = g.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), &v| (a.min(finite(v)), b.max(finite(v))));
    let span = (hi - lo).max(0.0);
    let levels = if span <= 0.0 { 1 } else { ((span / (threshold * 0.5)).ceil() as usize + 1).clamp(2, MAX_LEVELS) };
    let step = if levels > 1 { span / (levels - 1) as f32 } else { 1.0 };
    let reach = if levels > 1 { threshold.max(step * 1.01) } else { f32::INFINITY };
    // A reduced grid for wide sigmas: the blur is smooth at that scale anyway.
    let k = ((sigma / 1.5).round() as usize).clamp(1, 16);
    let (lw, lh) = (w.div_ceil(k), h.div_ceil(k));
    let reduce = |src: &[f32]| -> Vec<f32> {
        par_map(lw * lh, |i| {
            let (lx, ly) = (i % lw, i / lw);
            let (mut sum, mut cnt) = (0.0f32, 0.0f32);
            for y in ly * k..((ly + 1) * k).min(h) {
                for x in lx * k..((lx + 1) * k).min(w) {
                    sum += finite(src[y * w + x]);
                    cnt += 1.0;
                }
            }
            if cnt > 0.0 { sum / cnt } else { 0.0 }
        })
    };
    let (fl, gl) = if k == 1 { (f.iter().map(|&v| finite(v)).collect(), g.iter().map(|&v| finite(v)).collect()) } else { (reduce(f), reduce(g)) };
    let mut base = vec![0.0f32; n];
    let mut weight = vec![0.0f32; n];
    // A few levels are blurred at once (in parallel), then folded into the base one by one.
    let blur_level = |level: usize| {
        let at = lo + step * level as f32;
        let mut buf = vec![0.0f32; lw * lh * 2];
        for (i, pair) in buf.chunks_exact_mut(2).enumerate() {
            let d = (gl[i] - at) / reach;
            let wgt = (1.0 - d * d).max(0.0);
            pair[0] = wgt * fl[i];
            pair[1] = wgt;
        }
        gauss_blur_n(&mut buf, lw, lh, 2, sigma / k as f32);
        buf
    };
    let all: Vec<usize> = (0..levels).collect();
    for batch in all.chunks(LEVEL_BATCH) {
        let blurred = par_map(batch.len(), |j| blur_level(batch[j]));
        for (&level, buf) in batch.iter().zip(&blurred) {
            let at = lo + step * level as f32;
            // This level's share of each pixel: the hat between neighbouring levels.
            let sample = |x: usize, y: usize| -> Option<f32> {
                let (fx, fy) = (((x as f32 + 0.5) / k as f32 - 0.5).max(0.0), ((y as f32 + 0.5) / k as f32 - 0.5).max(0.0));
                let (x0, y0) = ((fx as usize).min(lw - 1), (fy as usize).min(lh - 1));
                let (x1, y1) = ((x0 + 1).min(lw - 1), (y0 + 1).min(lh - 1));
                let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
                let get = |xx: usize, yy: usize| {
                    let j = (yy * lw + xx) * 2;
                    (buf[j], buf[j + 1])
                };
                let lerp = |a: (f32, f32), b: (f32, f32), t: f32| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                let (num, den) = lerp(lerp(get(x0, y0), get(x1, y0), tx), lerp(get(x0, y1), get(x1, y1), tx), ty);
                (den > 1e-6).then(|| num / den)
            };
            par_rows2(&mut base, &mut weight, w, |y, brow, wrow| {
                for (x, (b, wt)) in brow.iter_mut().zip(wrow.iter_mut()).enumerate() {
                    let i = y * w + x;
                    let share = if levels > 1 { (1.0 - ((finite(g[i]) - at) / step).abs()).max(0.0) } else { 1.0 };
                    if share > 0.0
                        && let Some(v) = sample(x, y)
                    {
                        *b += share * v;
                        *wt += share;
                    }
                }
            });
        }
    }
    base.iter_mut().zip(weight).zip(f).for_each(|((b, wt), &v)| *b = if wt > 1e-6 { *b / wt } else { finite(v) });
    base
}

/// The log luminance a Local Adaptation base is compressed toward.
#[derive(Clone, Copy)]
enum Anchor {
    /// The brightest visible base, which becomes white.
    White,
    /// The mean visible base, which stays put.
    Mean,
}

fn local_adaptation(px: &mut [[f32; 4]], w: usize, h: usize, p: &HdrToning, anchor: Anchor) {
    if px.is_empty() {
        return;
    }
    const EPS: f32 = 1e-4;
    let logl: Vec<f32> = par_map(px.len(), |i| {
        let q = px[i];
        match anchor {
            // Linear light, as Reference tones its 32-bit data.
            Anchor::White => (luma([q[0], q[1], q[2]].map(|v| srgb_to_linear(v.clamp(0.0, 1.0)))).max(0.0) + BLACK).ln(),
            Anchor::Mean => (luma([q[0], q[1], q[2]]).max(0.0) + EPS).ln(),
        }
    });
    let base = match anchor {
        Anchor::White => edge_aware_base(&logl, &logl, w, h, p.radius.max(1.0) * RADIUS_SIGMA, p.strength.max(0.01)),
        Anchor::Mean => {
            let mut base = logl.clone();
            gauss_blur_n(&mut base, w, h, 1, p.radius.max(1.0) / 2.0);
            base
        }
    };
    // Only visible pixels are toned, so only they set the anchor.
    let visible = || base.iter().zip(px.iter()).filter(|(_, q)| q[3] > 0.0).map(|(b, _)| *b);
    let (anchor_log, compress) = match anchor {
        Anchor::White => {
            let (lo, hi) = visible().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), v| (a.min(v), b.max(v)));
            (hi, (OUTPUT_SPAN / (hi - lo).max(1e-6)).min(MAX_STRETCH))
        }
        Anchor::Mean => {
            let n = visible().count().max(1) as f32;
            (visible().sum::<f32>() / n, 1.0 / (1.0 + p.strength.max(0.0)))
        }
    };
    let detail = 1.0 + p.detail / 100.0;
    let exposure = 2f32.powf(p.exposure);
    let gamma = p.gamma.clamp(0.01, 9.99);
    let mut sorted = p.curve.clone();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let highlight = HdrHighlight::new(p.highlight);
    // Per-pixel tone map: embarrassingly parallel (base/logl read by index).
    par_rows(px, w, 1, |y, row| {
        for (x, q) in row.iter_mut().enumerate() {
            let i = y * w + x;
            if q[3] <= 0.0 {
                continue;
            }
            let c = [q[0], q[1], q[2]];
            let l0 = luma(c).max(0.0) + EPS;
            // The base is compressed, the detail kept (boosted by Detail): across an edge
            // stronger than Strength the base keeps its sides apart, so there is no halo.
            let toned = match anchor {
                Anchor::White => linear_to_srgb(((WHITE_LOG + (base[i] - anchor_log) * compress + (logl[i] - base[i]) * detail).exp() * exposure).max(0.0)),
                Anchor::Mean => (anchor_log + (base[i] - anchor_log) * compress + (logl[i] - base[i]) * detail).exp() * exposure,
            };
            // The contract is "lower = more contrast", i.e. gamma is the divisor of
            // the exponent, matching the crate's other gamma controls (hdr.rs, proof_sim.rs).
            let mut l1 = toned.max(0.0).powf(1.0 / gamma);
            l1 = highlight.apply(f64::from(l1)) as f32;
            // A tone past f32 (a low Gamma or a strong local contrast) saturates at white (#14723).
            if !l1.is_finite() {
                l1 = if l1.is_nan() { 0.0 } else { l1.signum() };
            }
            l1 = curve_eval(&sorted, l1.clamp(0.0, 1.0));
            let mut out = match anchor {
                // The colour keeps its linear-light proportions, as Reference's 32-bit toning does.
                Anchor::White => {
                    let lin = c.map(|v| srgb_to_linear(v.clamp(0.0, 1.0)));
                    let ratio = srgb_to_linear(l1) / (luma(lin).max(0.0) + EPS);
                    lin.map(|v| linear_to_srgb((v * ratio).max(0.0)))
                }
                Anchor::Mean => {
                    let ratio = l1 / l0;
                    c.map(|v| v * ratio)
                }
            };
            // Saturation then vibrance (less saturated colours move more), around the new luminance.
            let ll = luma(out);
            let sat_now = {
                let (mx, mn) = (out[0].max(out[1]).max(out[2]), out[0].min(out[1]).min(out[2]));
                if mx > 0.0 { (mx - mn) / mx } else { 0.0 }
            };
            let s = 1.0 + p.saturation / 100.0 + p.vibrance / 100.0 * (1.0 - sat_now);
            out = out.map(|v| ll + (v - ll) * s.max(0.0));
            q[0] = out[0].clamp(0.0, 1.0);
            q[1] = out[1].clamp(0.0, 1.0);
            q[2] = out[2].clamp(0.0, 1.0);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(w: usize, h: usize) -> Vec<[f32; 4]> {
        (0..w * h)
            .map(|i| {
                let x = (i % w) as f32 / (w - 1) as f32;
                [x, x * 0.8, x * 0.6 + 0.1, 1.0]
            })
            .collect()
    }

    #[test]
    fn replace_color_only_touches_matching_pixels() {
        let mut px = vec![[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0]];
        let m = replace_color(&mut px, [1.0, 0.0, 0.0], 40.0, 120.0, 0.0, 0.0);
        assert_eq!(m[1], 0.0);
        assert!(px[0][1] > 0.9 && px[0][0] < 0.1, "{:?}", px[0]);
        assert_eq!(px[1], [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn match_color_moves_statistics_toward_source() {
        let src: Vec<[f32; 4]> = (0..64).map(|i| [0.8, 0.4 + (i % 8) as f32 * 0.02, 0.2, 1.0]).collect();
        let mut tgt: Vec<[f32; 4]> = (0..64).map(|i| [0.2, 0.3, 0.6 + (i % 8) as f32 * 0.03, 1.0]).collect();
        let s = lab_stats(&src, None).unwrap();
        let t = lab_stats(&tgt, None).unwrap();
        match_color(&mut tgt, &t, Some(&s), &MatchColor::default());
        let after = lab_stats(&tgt, None).unwrap();
        for k in 0..3 {
            assert!((after.mean[k] - s.mean[k]).abs() < (t.mean[k] - s.mean[k]).abs() * 0.2 + 1.0, "{k}: {after:?} vs {s:?}");
        }
        // Neutralize with no source: the mean colour goes gray.
        let mut tint: Vec<[f32; 4]> = (0..16).map(|i| [0.7, 0.5, 0.3 + i as f32 * 0.01, 1.0]).collect();
        let t = lab_stats(&tint, None).unwrap();
        match_color(&mut tint, &t, None, &MatchColor { neutralize: true, ..Default::default() });
        let n = lab_stats(&tint, None).unwrap();
        assert!(n.mean[1].abs() < 2.0 && n.mean[2].abs() < 2.0, "{n:?}");
    }

    #[test]
    fn hdr_toning_compresses_range_and_keeps_bounds() {
        let mut px = ramp(40, 10);
        hdr_toning(&mut px, 40, 10, &HdrToning { strength: 2.0, detail: 0.0, saturation: 0.0, ..Default::default() });
        let l0 = luma([px[2][0], px[2][1], px[2][2]]);
        let l1 = luma([px[38][0], px[38][1], px[38][2]]);
        assert!(l1 > l0);
        assert!(px.iter().all(|q| q[..3].iter().all(|v| (0.0..=1.0).contains(v))));
        // A toning curve that inverts luminance flips the order.
        let mut px = ramp(40, 10);
        hdr_toning(&mut px, 40, 10, &HdrToning { strength: 0.0, detail: 0.0, saturation: 0.0, curve: vec![(0.0, 1.0), (1.0, 0.0)], ..Default::default() });
        assert!(luma([px[2][0], px[2][1], px[2][2]]) > luma([px[38][0], px[38][1], px[38][2]]));
    }
}

#[cfg(test)]
mod hdr_toning_highlight_tests;

#[cfg(test)]
mod hdr_toning_range_tests;

#[cfg(test)]
mod hdr_toning_measured_tests;
