//! Generic dab-driven stroke machinery for the retouching tools (Clone Stamp, Healing Brush, Spot
//! Healing, Dodge/Burn/Sponge, Blur/Sharpen, Smudge, History Brush).
//!
//! Two stroke shapes cover every retouching tool:
//!
//! * **Accumulate, then composite** ([`stroke_coverage`] + [`apply_coverage`]): the stroke's dabs build
//!   up one coverage map (flow builds up, capped at 1), and a *paint image* computed once from the
//!   pre-stroke state (a cloned source, a healed patch, an earlier history state…) is composited
//!   through it at the stroke's opacity. Pixels painted earlier in the same stroke are never re-sampled.
//! * **Sequential dabs** ([`apply_dab_stroke`]): each dab edits a working copy in place (so dab *n*
//!   sees the result of dab *n − 1*, as Dodge, Blur or Smudge need), and the finished working copy is
//!   mixed back at the stroke's opacity.
//!
//! All pixel data here is the surface's *native* channels as normalised `f32` (any depth, any colour
//! model); colour-space-specific work happens in the callbacks.

use photosplice_color::{BlendMode, PixelFormat};
use photosplice_geom::{Rect, TILE_SIZE};
use photosplice_raster::{Surface, from_rgba_into, to_rgba};

use crate::{Dab, Stroke, dab_coverage, dabs};

/// A rectangle of native-channel pixels (`rect.width() × rect.height() × ch` floats, row-major).
#[derive(Clone, Debug, PartialEq)]
pub struct Region {
    pub rect: Rect,
    pub ch: usize,
    pub data: Vec<f32>,
}

impl Region {
    /// A zeroed region.
    pub fn new(rect: Rect, ch: usize) -> Self {
        Self { rect, ch, data: vec![0.0; rect.width() as usize * rect.height() as usize * ch] }
    }
    /// Read `rect` from a surface.
    pub fn read(s: &Surface, rect: Rect) -> Self {
        Self { rect, ch: s.channels(), data: s.read_region(rect) }
    }
    pub fn width(&self) -> usize {
        self.rect.width() as usize
    }
    pub fn height(&self) -> usize {
        self.rect.height() as usize
    }
    /// Pixel index of document coordinate `(x, y)` (must lie inside `rect`).
    #[inline]
    pub fn index(&self, x: i32, y: i32) -> usize {
        (y - self.rect.y0) as usize * self.width() + (x - self.rect.x0) as usize
    }
    #[inline]
    pub fn px(&self, x: i32, y: i32) -> &[f32] {
        let i = self.index(x, y) * self.ch;
        &self.data[i..i + self.ch]
    }
    #[inline]
    pub fn px_mut(&mut self, x: i32, y: i32) -> &mut [f32] {
        let i = self.index(x, y) * self.ch;
        let n = self.ch;
        &mut self.data[i..i + n]
    }
    /// Copy of the sub-rectangle `r` (clipped to this region).
    pub fn crop(&self, r: Rect) -> Region {
        let r = r.intersect(&self.rect);
        let mut out = Region::new(r, self.ch);
        let (w, n) = (r.width() as usize, self.ch);
        for y in r.y0..r.y1 {
            let s = self.index(r.x0, y) * n;
            let d = (y - r.y0) as usize * w * n;
            out.data[d..d + w * n].copy_from_slice(&self.data[s..s + w * n]);
        }
        out
    }
    /// Write this region into a surface.
    pub fn write(&self, s: &mut Surface) {
        s.write_region(self.rect, &self.data);
    }
}

/// One dab's footprint: coverage (hardness falloff × dab alpha) over its bounding rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct Footprint {
    pub dab: Dab,
    /// Position of the dab in the stroke (0 = first).
    pub index: usize,
    pub rect: Rect,
    /// `rect.width() × rect.height()` coverage values in 0..1 (already multiplied by flow/pressure).
    pub cov: Vec<f32>,
}

impl Footprint {
    #[inline]
    pub fn at(&self, x: i32, y: i32) -> f32 {
        self.cov[(y - self.rect.y0) as usize * self.rect.width() as usize + (x - self.rect.x0) as usize]
    }
}

/// Bounding rectangle of a dab (1 px of anti-aliasing slack included).
pub fn dab_rect(d: &Dab) -> Rect {
    crate::render::rect_around(d, d.radius)
}

/// Rasterize one dab's coverage.
pub fn footprint(d: &Dab, index: usize, hardness: f32) -> Footprint {
    // A soft tip paints past its nominal radius.
    let rect = crate::render::rect_around(d, crate::tip_reach(d.radius, hardness).max(d.radius));
    let (cx, cy) = (d.center.x as f32, d.center.y as f32);
    let mut cov = Vec::with_capacity(rect.width() as usize * rect.height() as usize);
    for y in rect.y0..rect.y1 {
        for x in rect.x0..rect.x1 {
            let dist = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            cov.push(dab_coverage(dist, d.radius, hardness) * d.alpha);
        }
    }
    Footprint { dab: *d, index, rect, cov }
}

/// Union of the dabs' rectangles.
pub fn stroke_bounds(ds: &[Dab]) -> Rect {
    ds.iter().fold(Rect::EMPTY, |r, d| r.union(&dab_rect(d)))
}

/// Accumulated coverage of a whole stroke: dabs build up (`c ← c + d·(ceil − c)`, "flow"), capped at
/// each dab's opacity ceiling; stroke-level masks (dual brush, texture) applied. Returns the stroke
/// bounds and `width × height` coverage values. Uses the full brush engine (tips and dynamics).
pub fn stroke_coverage(stroke: &Stroke) -> (Rect, Vec<f32>) {
    let mut r = crate::StrokeRenderer::new(&stroke.brush, None, 1.0);
    r.push(&stroke.points);
    r.finish();
    r.dense_coverage()
}

/// Index of the alpha channel, if the format has one.
#[inline]
pub fn alpha_index(fmt: &PixelFormat) -> Option<usize> {
    fmt.alpha.then(|| fmt.mode.color_channels())
}

/// Normal-mode "source over destination" at coverage `k`, in native channels (colour channels are
/// channel-agnostic, so this works for RGB, Gray, CMYK, Lab… at any depth).
#[inline]
pub fn over_native(fmt: &PixelFormat, dst: &mut [f32], src: &[f32], k: f32, lock_transparency: bool) {
    match alpha_index(fmt) {
        Some(a) => {
            let (da, sa) = (dst[a], src[a] * k);
            let oa = sa + da * (1.0 - sa);
            if oa > 0.0 {
                for c in 0..a {
                    dst[c] = (src[c] * sa + dst[c] * da * (1.0 - sa)) / oa;
                }
            }
            if !lock_transparency {
                dst[a] = oa;
            }
        }
        None => {
            for c in 0..dst.len() {
                dst[c] += (src[c] - dst[c]) * k;
            }
        }
    }
}

/// How a stroke lays its paint: blended in a layer blend mode, or in one of Reference's
/// painting-only modes, which are not layer blend modes: Behind paints beneath the pixels already
/// there (only the layer's transparency takes paint) and Clear paints transparency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintMode {
    Blend(BlendMode),
    Behind,
    Clear,
}

impl From<BlendMode> for PaintMode {
    fn from(m: BlendMode) -> Self {
        PaintMode::Blend(m)
    }
}

/// Reference's Behind at coverage `k`, in native channels (alpha last): `src` goes beneath `dst`,
/// so its share is `src α × k × (1 − dst α)` and what is there stays on top. An opaque pixel, and a
/// target without alpha, are left exactly as they are.
#[inline]
pub fn behind_native(fmt: &PixelFormat, dst: &mut [f32], src: &[f32], k: f32) {
    let Some(a) = alpha_index(fmt) else { return };
    let (Some(&da), Some(&sa)) = (dst.get(a), src.get(a)) else { return };
    if da >= 1.0 {
        return;
    }
    let under = sa * k.min(1.0) * (1.0 - da);
    let alpha = da + under;
    if alpha <= 0.0 {
        return;
    }
    for (d, s) in dst.iter_mut().zip(src).take(a) {
        *d = (*d * da + *s * under) / alpha;
    }
    dst[a] = alpha;
}

/// Reference's Clear at coverage `k`, in native channels: the pixel's alpha falls by `k`, its colour
/// stays. A target without alpha is left as it is.
#[inline]
pub fn clear_native(fmt: &PixelFormat, dst: &mut [f32], k: f32) {
    if let Some(v) = alpha_index(fmt).and_then(|a| dst.get_mut(a)) {
        *v *= 1.0 - k.clamp(0.0, 1.0);
    }
}

/// Composite a paint image through a coverage map onto `target`.
///
/// `paint` must cover `rect`; `cov` has one value per pixel of `rect`. The per-pixel weight is
/// `cov × opacity × selection`. Non-normal blend modes composite in straight RGBA (W3C formula);
/// Behind and Clear ([`PaintMode`]) leave locked transparency as it is.
#[allow(clippy::too_many_arguments)]
pub fn apply_coverage(
    target: &mut Surface,
    rect: Rect,
    cov: &[f32],
    opacity: f32,
    selection: Option<&Surface>,
    lock_transparency: bool,
    paint: &Region,
    mode: impl Into<PaintMode>,
) -> Rect {
    composite_coverage(target, rect, cov, opacity, selection, lock_transparency, paint, mode.into(), false)
}

/// [`apply_coverage`] for the History Brush (#14701): in Normal mode the paint image *replaces*
/// the pixels at the per-pixel weight (a premultiplied mix, alpha included), so a transparent
/// source pixel clears what is there instead of leaving it under the restored pixels. Other
/// modes, locked transparency and targets without alpha composite as [`apply_coverage`] does.
#[allow(clippy::too_many_arguments)]
pub fn restore_coverage(
    target: &mut Surface,
    rect: Rect,
    cov: &[f32],
    opacity: f32,
    selection: Option<&Surface>,
    lock_transparency: bool,
    paint: &Region,
    mode: impl Into<PaintMode>,
) -> Rect {
    composite_coverage(target, rect, cov, opacity, selection, lock_transparency, paint, mode.into(), true)
}

#[allow(clippy::too_many_arguments)]
fn composite_coverage(
    target: &mut Surface,
    rect: Rect,
    cov: &[f32],
    opacity: f32,
    selection: Option<&Surface>,
    lock_transparency: bool,
    paint: &Region,
    mode: PaintMode,
    replace: bool,
) -> Rect {
    if rect.is_empty() {
        return Rect::EMPTY;
    }
    // Behind and Clear change only the transparency: locked, there is nothing for them to do.
    if lock_transparency && matches!(mode, PaintMode::Behind | PaintMode::Clear) {
        return Rect::EMPTY;
    }
    let blend = match mode {
        PaintMode::Blend(b) => b,
        PaintMode::Behind | PaintMode::Clear => BlendMode::Normal,
    };
    let fmt = target.format();
    let n = fmt.channels();
    let mut region = target.read_region(rect);
    let w = rect.width() as usize;
    let a = alpha_index(&fmt);
    for (i, c) in cov.iter().enumerate() {
        let x = rect.x0 + (i % w) as i32;
        let y = rect.y0 + (i / w) as i32;
        let sel = selection.map_or(1.0, |s| s.sample_channel(x, y, 0));
        let k = (c * opacity * sel).min(1.0);
        if k <= 0.0 {
            continue;
        }
        let px = &mut region[i * n..(i + 1) * n];
        if lock_transparency && a.is_some_and(|a| px[a] <= 0.0) {
            continue;
        }
        let src = paint.px(x, y);
        if mode == PaintMode::Behind {
            behind_native(&fmt, px, src, k);
        } else if mode == PaintMode::Clear {
            clear_native(&fmt, px, k);
        } else if blend == BlendMode::Normal {
            match a {
                Some(a) if replace && !lock_transparency => mix_premultiplied(px, src, a, k),
                _ => over_native(&fmt, px, src, k, lock_transparency),
            }
        } else {
            let d = to_rgba(&fmt, px);
            let s = to_rgba(&fmt, src);
            let mut o = photosplice_color::blend::composite(blend, d, s, k);
            if lock_transparency {
                o[3] = d[3];
            }
            let mut enc = [0.0f32; 8];
            from_rgba_into(&fmt, o, &mut enc);
            px.copy_from_slice(&enc[..n]);
        }
    }
    target.write_region(rect, &region);
    rect
}

/// Run a sequential-dab stroke: `effect(work, footprint)` edits the working copy for each dab in
/// order; the result is mixed back at `stroke.brush.opacity × selection`.
///
/// The working copy covers the stroke bounds grown by `halo` pixels so neighbourhood effects (blur,
/// sharpen) can read around each dab; only the stroke bounds are written back. With
/// `lock_transparency`, alpha is preserved. Returns the damaged rectangle, or [`StrokeTooLarge`]
/// when the working copy would not fit the budget (nothing is painted).
pub fn apply_dab_stroke(
    target: &mut Surface,
    stroke: &Stroke,
    selection: Option<&Surface>,
    lock_transparency: bool,
    halo: i32,
    mut effect: impl FnMut(&mut Region, &Footprint),
) -> Result<Rect, StrokeTooLarge> {
    let ds = dabs(stroke);
    if ds.is_empty() {
        return Ok(Rect::EMPTY);
    }
    let ctx = crate::BrushContext::new(&stroke.brush);
    let bounds = ds.iter().fold(Rect::EMPTY, |r, d| r.union(&ctx.dab_rect(d, false)));
    let outer = Rect::new(
        bounds.x0.saturating_sub(halo),
        bounds.y0.saturating_sub(halo),
        bounds.x1.saturating_add(halo),
        bounds.y1.saturating_add(halo),
    );
    // The working copy is dense over the whole stroke rectangle, so two distant dabs ask for the
    // area between them. Refuse before reading it (#11070).
    if !fits_dab_stroke_budget(outer, target.channels()) {
        return Err(StrokeTooLarge);
    }
    // One dense working plane over the grown bounds and nothing else: the originals stay in
    // `target`, which no effect writes, and the mix-back re-reads them a tile row at a time. An
    // `orig` plane and a cropped mix buffer used to ride along and dominated a long thin stroke's
    // memory (#11135).
    let mut work = Region::read(target, outer);
    for (i, d) in ds.iter().enumerate() {
        effect(&mut work, &ctx.footprint(d, i));
    }
    mix_back_banded(target, &work, bounds, stroke.brush.opacity, selection, lock_transparency);
    Ok(bounds)
}

/// A sequential-dab stroke whose dense working copy would exceed the memory budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrokeTooLarge;

impl std::fmt::Display for StrokeTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stroke too large")
    }
}

impl std::error::Error for StrokeTooLarge {}

/// Bytes a sequential-dab stroke's dense working copy over the grown stroke rectangle may take,
/// `f32` samples. The mix back adds at most one tile row of the stroke bounds (#11135).
const MAX_DAB_STROKE_BYTES: u64 = if cfg!(target_pointer_width = "64") { 4 << 30 } else { 1 << 30 };

/// Whether [`apply_dab_stroke`]'s `channels`-deep working plane over `outer` fits [`MAX_DAB_STROKE_BYTES`].
fn fits_dab_stroke_budget(outer: Rect, channels: usize) -> bool {
    (outer.width() as u64)
        .checked_mul(outer.height() as u64)
        .and_then(|px| px.checked_mul(channels as u64)?.checked_mul(size_of::<f32>() as u64))
        .is_some_and(|b| b <= MAX_DAB_STROKE_BYTES)
}

/// [`mix_back`] without keeping the originals: `target` still holds them untouched when this
/// runs, so it walks `rect` in bands, reading each band of originals straight from `target`,
/// mixing the working pixels over it at `opacity × selection`, and writing the band back. The
/// arithmetic is bit-for-bit [`mix_back`]'s, with a band of scratch instead of a second full plane
/// (#11135).
///
/// The bands follow the tile rows, so each tile of `target` is read and written once, as with a
/// whole plane. The selection is read a row at a time (one tile lookup per tile run).
fn mix_back_banded(target: &mut Surface, work: &Region, rect: Rect, opacity: f32, selection: Option<&Surface>, lock_transparency: bool) {
    let fmt = target.format();
    let a = alpha_index(&fmt);
    let n = work.ch;
    let w = rect.width() as usize;
    let opacity = opacity.clamp(0.0, 1.0);
    let mut band = Vec::new();
    let mut sel_row = vec![1.0f32; if selection.is_some() { w } else { 0 }];
    let mut y0 = rect.y0;
    while y0 < rect.y1 {
        // The start of the next tile row; saturating, so the last tile row of the plane ends there.
        let y1 = (y0.div_euclid(TILE_SIZE) + 1).saturating_mul(TILE_SIZE).min(rect.y1);
        let rows = Rect::new(rect.x0, y0, rect.x1, y1);
        target.read_region_into(rows, &mut band);
        for y in y0..y1 {
            let row_off = (y - y0) as usize * w * n;
            if let Some(s) = selection {
                s.sample_row_strided(y, rect.x0, 1, 0, &mut sel_row);
            }
            for x in rect.x0..rect.x1 {
                let sel = if selection.is_some() { sel_row.get((x - rect.x0) as usize).copied().unwrap_or(1.0) } else { 1.0 };
                let k = opacity * sel;
                if k <= 0.0 {
                    continue;
                }
                let i = row_off + (x - rect.x0) as usize * n;
                let Some(o) = band.get_mut(i..i + n) else { continue };
                mix_px(o, work.px(x, y), a, k, lock_transparency);
            }
        }
        target.write_region(rows, &band);
        y0 = y1;
    }
}

/// One pixel of the sequential-dab mix back: `o ← lerp(o, wv, k)`, premultiplied when alpha changes.
#[inline]
fn mix_px(o: &mut [f32], wv: &[f32], a: Option<usize>, k: f32, lock_transparency: bool) {
    match a {
        // Alpha changes: mix premultiplied, so colour under transparent pixels doesn't bleed in.
        Some(a) if !lock_transparency => mix_premultiplied(o, wv, a, k),
        _ => {
            for (c, (o, w)) in o.iter_mut().zip(wv).enumerate() {
                if lock_transparency && Some(c) == a {
                    continue;
                }
                *o += (w - *o) * k;
            }
        }
    }
}

/// Mix a sequential-dab stroke's working pixels `work` back over the original `orig` at
/// `opacity × selection` inside `rect`, and write that area to `target`: the last step of
/// [`apply_dab_stroke`], shared with live previews that run the dabs as they come.
pub fn mix_back(target: &mut Surface, orig: &Region, work: &Region, rect: Rect, opacity: f32, selection: Option<&Surface>, lock_transparency: bool) {
    let fmt = target.format();
    let a = alpha_index(&fmt);
    let mut out = orig.crop(rect);
    let n = out.ch;
    let opacity = opacity.clamp(0.0, 1.0);
    for y in rect.y0..rect.y1 {
        for x in rect.x0..rect.x1 {
            let k = opacity * selection.map_or(1.0, |s| s.sample_channel(x, y, 0));
            if k <= 0.0 {
                continue;
            }
            let wv = work.px(x, y);
            let i = out.index(x, y) * n;
            let o = &mut out.data[i..i + n];
            mix_px(o, wv, a, k, lock_transparency);
        }
    }
    out.write(target);
}

/// `dst ← lerp(dst, src, k)` in premultiplied space (straight in, straight out; `a` = alpha index).
/// Where the result is fully transparent the colour is mixed straight, so it stays defined.
#[inline]
pub fn mix_premultiplied(dst: &mut [f32], src: &[f32], a: usize, k: f32) {
    let (Some(&da), Some(&sa)) = (dst.get(a), src.get(a)) else { return };
    // Weighted, not `d + (s - d) * k`: at k = 1 the destination drops out exactly, even for
    // large 32-bit values (or a tiny alpha next to 1) where the difference would round away the source.
    let oa = da * (1.0 - k) + sa * k;
    for (c, (d, s)) in dst.iter_mut().zip(src).enumerate() {
        if c == a {
            continue;
        }
        *d = if oa > 0.0 { (*d * da * (1.0 - k) + *s * sa * k) / oa } else { *d * (1.0 - k) + *s * k };
    }
    if let Some(d) = dst.get_mut(a) {
        *d = oa;
    }
}

/// Smudge state: a colour buffer carried from dab to dab (centred on the dab), which is laid down at
/// `strength` and then re-picks-up the pixels under the dab. Use with [`apply_dab_stroke`].
#[derive(Clone, Debug)]
pub struct Smudge {
    /// 0..1: how much carried colour each dab lays down (and keeps).
    pub strength: f32,
    /// Finger painting: start the stroke with this native-channel colour instead of the pixels under
    /// the first dab.
    pub finger: Option<Vec<f32>>,
    radius: i32,
    /// Alpha channel index: when set, the carried colour is premultiplied, so smudging into or out
    /// of transparency never drags in the (meaningless) colour of transparent pixels.
    alpha: Option<usize>,
    /// Carried colour (premultiplied when `alpha` is set).
    carry: Option<Vec<f32>>,
}

impl Smudge {
    pub fn new(strength: f32, finger: Option<Vec<f32>>, max_brush_size: f32) -> Self {
        Self { strength: strength.clamp(0.0, 1.0), finger, radius: (max_brush_size / 2.0).ceil() as i32 + 2, alpha: None, carry: None }
    }

    /// Mix in premultiplied space using alpha channel `a` (the format's [`alpha_index`]).
    pub fn with_alpha(mut self, a: Option<usize>) -> Self {
        self.alpha = a;
        self
    }

    /// Apply one dab to the working copy.
    pub fn dab(&mut self, work: &mut Region, fp: &Footprint) {
        let (r, n) = (self.radius, work.ch);
        let side = (2 * r + 1) as usize;
        let (cx, cy) = (fp.dab.center.x.floor() as i32, fp.dab.center.y.floor() as i32);
        let wr = work.rect;
        let alpha = self.alpha.filter(|a| *a < n);
        let clamp_px = |work: &Region, x: i32, y: i32| -> Vec<f32> {
            let mut v = work.px(x.clamp(wr.x0, wr.x1 - 1), y.clamp(wr.y0, wr.y1 - 1)).to_vec();
            premultiply(&mut v, alpha);
            v
        };
        let carry = self.carry.get_or_insert_with(|| {
            let mut c = vec![0.0f32; side * side * n];
            for qy in 0..side {
                for qx in 0..side {
                    let v = match &self.finger {
                        Some(f) => {
                            let mut f = f.clone();
                            f.resize(n, 1.0);
                            premultiply(&mut f, alpha);
                            f
                        }
                        None => clamp_px(work, cx + qx as i32 - r, cy + qy as i32 - r),
                    };
                    c[(qy * side + qx) * n..(qy * side + qx + 1) * n].copy_from_slice(&v[..n]);
                }
            }
            c
        });
        // Lay down the carried colour.
        for y in fp.rect.y0.max(wr.y0)..fp.rect.y1.min(wr.y1) {
            for x in fp.rect.x0.max(wr.x0)..fp.rect.x1.min(wr.x1) {
                let k = fp.at(x, y) * self.strength;
                let (qx, qy) = (x - cx + r, y - cy + r);
                if k <= 0.0 || qx < 0 || qy < 0 || qx >= side as i32 || qy >= side as i32 {
                    continue;
                }
                let q = (qy as usize * side + qx as usize) * n;
                let px = work.px_mut(x, y);
                match alpha {
                    Some(a) => {
                        // Back to straight for the mix (premultiplied lerp towards the carried colour).
                        let ca = carry[q + a];
                        let mut buf = [0.0f32; 16];
                        let m = n.min(buf.len());
                        buf[..m].copy_from_slice(&carry[q..q + m]);
                        let src = &mut buf[..m];
                        if ca > 1e-6 {
                            for (c, v) in src.iter_mut().enumerate() {
                                if c != a {
                                    *v /= ca;
                                }
                            }
                        }
                        mix_premultiplied(px, src, a, k);
                    }
                    None => {
                        for c in 0..n {
                            px[c] += (carry[q + c] - px[c]) * k;
                        }
                    }
                }
            }
        }
        // Pick up: the carried colour keeps `strength` of itself.
        let keep = self.strength;
        for qy in 0..side {
            for qx in 0..side {
                let (x, y) = (cx + qx as i32 - r, cy + qy as i32 - r);
                if !wr.contains(x, y) {
                    continue;
                }
                let q = (qy * side + qx) * n;
                let px = work.px(x, y);
                let pa = alpha.map_or(1.0, |a| px[a]);
                for c in 0..n {
                    let v = if alpha.is_some_and(|a| a != c) { px[c] * pa } else { px[c] };
                    carry[q + c] = carry[q + c] * keep + v * (1.0 - keep);
                }
            }
        }
    }
}

/// Premultiply a straight pixel in place (no-op without alpha).
fn premultiply(px: &mut [f32], alpha: Option<usize>) {
    let Some(pa) = alpha.and_then(|a| px.get(a).copied()) else { return };
    for (c, v) in px.iter_mut().enumerate() {
        if Some(c) != alpha {
            *v *= pa;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BrushSettings, StrokePoint};
    use photosplice_geom::Point;

    fn stroke(points: &[(f64, f64)], size: f32, hardness: f32) -> Stroke {
        Stroke {
            brush: BrushSettings { size, hardness, spacing: 0.25, pressure_size: false, ..Default::default() },
            points: points.iter().map(|&(x, y)| StrokePoint::new(x, y, 1.0)).collect(),
        }
    }

    #[test]
    fn coverage_matches_apply_stroke_bounds() {
        let st = stroke(&[(10.0, 10.0), (40.0, 12.0)], 8.0, 1.0);
        let (r, cov) = stroke_coverage(&st);
        assert!(r.contains(10, 10) && r.contains(40, 12));
        let w = r.width() as usize;
        assert!((cov[(10 - r.y0) as usize * w + (25 - r.x0) as usize] - 1.0).abs() < 1e-6);
        assert!(cov.iter().all(|c| (0.0..=1.0).contains(c)));
    }

    #[test]
    fn coverage_composite_copies_exactly_at_full_hardness() {
        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F, PixelFormat::CMYKA8, PixelFormat::GRAYA8] {
            let mut s = Surface::new(fmt);
            s.fill_rect(
                Rect::new(0, 0, 64, 64),
                &vec![0.2; fmt.channels()].iter().enumerate().map(|(i, v)| if i + 1 == fmt.channels() { 1.0 } else { *v }).collect::<Vec<_>>(),
            );
            let st = stroke(&[(20.0, 20.0)], 10.0, 1.0);
            let (r, cov) = stroke_coverage(&st);
            let mut paint = Region::new(r, fmt.channels());
            let n = fmt.channels();
            paint.data.iter_mut().enumerate().for_each(|(i, v)| *v = if fmt.alpha && i % n == n - 1 { 1.0 } else { 0.8 });
            apply_coverage(&mut s, r, &cov, 1.0, None, false, &paint, BlendMode::Normal);
            let p = s.pixel(20, 20);
            assert!(p[..n - 1].iter().all(|v| (v - 0.8).abs() < 1e-2) && p[n - 1] == 1.0, "{fmt:?} {p:?}");
            assert!((s.pixel(40, 40)[0] - 0.2).abs() < 1e-2);
        }
    }

    /// Behind and Clear through a coverage map, at every depth: Behind fills only transparency
    /// (an opaque pixel is untouched, a half-transparent one keeps its colour on top), Clear takes
    /// alpha by the coverage, and locked transparency takes neither.
    #[test]
    fn coverage_behind_and_clear_at_every_depth() {
        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F, PixelFormat::CMYKA8, PixelFormat::GRAYA8] {
            let n = fmt.channels();
            let a = n - 1;
            let px = |v: f32, alpha: f32| (0..n).map(|i| if i == a { alpha } else { v }).collect::<Vec<_>>();
            let mut s = Surface::new(fmt);
            s.fill_rect(Rect::new(0, 0, 10, 20), &px(0.2, 1.0));
            s.fill_rect(Rect::new(10, 0, 20, 20), &px(0.2, 0.5));
            let r = Rect::new(0, 0, 30, 20);
            let cov = vec![1.0; 30 * 20];
            let mut paint = Region::new(r, n);
            paint.data.iter_mut().enumerate().for_each(|(i, v)| *v = if i % n == a { 1.0 } else { 0.8 });
            let before = s.read_region(r);
            assert!(apply_coverage(&mut s, r, &cov, 0.5, None, true, &paint, PaintMode::Behind).is_empty(), "{fmt:?} locked");
            assert_eq!(s.read_region(r), before, "{fmt:?}: locked transparency takes nothing");
            apply_coverage(&mut s, r, &cov, 0.5, None, false, &paint, PaintMode::Behind);
            assert_eq!(s.pixel(5, 5), px(0.2, 1.0), "{fmt:?}: opaque pixels are untouched");
            // Half-transparent: 0.5 + 0.5 × 0.5 = 0.75, colour (0.2 × 0.5 + 0.8 × 0.25) / 0.75 = 0.4.
            let half = s.pixel(15, 5);
            assert!((half[a] - 0.75).abs() < 0.01 && (half[0] - 0.4).abs() < 0.01, "{fmt:?} {half:?}");
            let empty = s.pixel(25, 5);
            assert!((empty[a] - 0.5).abs() < 0.01 && (empty[0] - 0.8).abs() < 0.01, "{fmt:?} {empty:?}");
            apply_coverage(&mut s, r, &cov, 0.5, None, false, &paint, PaintMode::Clear);
            let cleared = s.pixel(5, 5);
            assert!((cleared[a] - 0.5).abs() < 0.01 && (cleared[0] - 0.2).abs() < 0.01, "{fmt:?}: Clear keeps the colour {cleared:?}");
        }
    }

    #[test]
    fn dab_stroke_runs_sequentially_and_respects_selection() {
        let mut s = Surface::new(PixelFormat::GRAY8);
        let mut sel = Surface::new(PixelFormat::GRAY8);
        sel.fill_rect(Rect::new(0, 0, 30, 100), &[1.0]);
        let st = stroke(&[(10.0, 10.0), (50.0, 10.0)], 6.0, 1.0);
        let mut seen = Vec::new();
        apply_dab_stroke(&mut s, &st, Some(&sel), false, 2, |work, fp| {
            seen.push(fp.index);
            for y in fp.rect.y0..fp.rect.y1 {
                for x in fp.rect.x0..fp.rect.x1 {
                    if fp.at(x, y) > 0.5 {
                        work.px_mut(x, y)[0] += 0.1;
                    }
                }
            }
        })
        .unwrap();
        assert!(seen.windows(2).all(|w| w[1] == w[0] + 1));
        assert!(s.pixel(20, 10)[0] > 0.1, "dabs accumulate");
        assert_eq!(s.pixel(40, 10)[0], 0.0, "outside the selection untouched");
    }

    #[test]
    fn smudge_drags_colour_along_the_stroke() {
        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F] {
            let mut s = Surface::new(fmt);
            s.fill_rect(Rect::new(0, 0, 100, 40), &[1.0, 1.0, 1.0, 1.0]);
            s.fill_rect(Rect::new(0, 0, 30, 40), &[1.0, 0.0, 0.0, 1.0]);
            let st = stroke(&[(20.0, 20.0), (70.0, 20.0)], 12.0, 1.0);
            let mut sm = Smudge::new(0.8, None, 12.0);
            apply_dab_stroke(&mut s, &st, None, false, 0, |w, fp| sm.dab(w, fp)).unwrap();
            // Red dragged to the right of the edge, fading with distance.
            let g = |x| s.pixel(x, 20)[1];
            assert!(g(35) < 0.5, "{fmt:?} {}", g(35));
            assert!(g(35) < g(60), "{fmt:?}");
            assert_eq!(s.pixel(35, 35)[1], 1.0, "off-stroke untouched");
            // Finger painting starts with the given colour.
            let mut s2 = Surface::new(fmt);
            s2.fill_rect(Rect::new(0, 0, 100, 40), &[1.0, 1.0, 1.0, 1.0]);
            let mut fg = Smudge::new(0.8, Some(vec![0.0, 0.0, 1.0, 1.0]), 12.0);
            apply_dab_stroke(&mut s2, &st, None, false, 0, |w, fp| fg.dab(w, fp)).unwrap();
            assert!(s2.pixel(22, 20)[0] < 0.5);
        }
    }

    #[test]
    fn smudge_into_transparency_leaves_no_dark_fringe() {
        // #207: straight mixing dragged the black of transparent pixels into the colour.
        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F] {
            let mut s = Surface::new(fmt);
            s.fill_rect(Rect::new(0, 0, 30, 40), &[1.0, 0.8, 0.0, 1.0]);
            let st = stroke(&[(20.0, 20.0), (70.0, 20.0)], 12.0, 0.5);
            let mut sm = Smudge::new(0.8, None, 12.0).with_alpha(Some(3));
            apply_dab_stroke(&mut s, &st, None, false, 0, |w, fp| sm.dab(w, fp)).unwrap();
            let mut smudged = 0;
            for x in 30..80 {
                for y in 14..27 {
                    let p = s.rgba(x, y);
                    if p[3] > 0.02 {
                        smudged += 1;
                        assert!(p[0] > 0.97 && (p[1] - 0.8).abs() < 0.03, "{fmt:?} ({x},{y}): {p:?} darkened");
                    }
                }
            }
            assert!(smudged > 50, "{fmt:?}: colour was dragged into the transparent area");
            // And at partial opacity the mix back is premultiplied too.
            let mut s = Surface::new(fmt);
            s.fill_rect(Rect::new(0, 0, 30, 40), &[1.0, 0.8, 0.0, 1.0]);
            let mut st = st.clone();
            st.brush.opacity = 0.5;
            let mut sm = Smudge::new(0.8, None, 12.0).with_alpha(Some(3));
            apply_dab_stroke(&mut s, &st, None, false, 0, |w, fp| sm.dab(w, fp)).unwrap();
            let p = s.rgba(34, 20);
            assert!(p[3] > 0.02 && p[0] > 0.97, "{fmt:?}: {p:?}");
        }
    }

    #[test]
    fn premultiplied_mix_ignores_colour_of_transparent_pixels() {
        let mut d = [0.0, 0.0, 0.0, 0.0];
        mix_premultiplied(&mut d, &[1.0, 0.5, 0.0, 1.0], 3, 0.25);
        assert_eq!(d, [1.0, 0.5, 0.0, 0.25]);
        let mut d = [0.2, 0.2, 0.2, 1.0];
        mix_premultiplied(&mut d, &[0.0, 0.0, 0.0, 0.0], 3, 1.0);
        assert_eq!(d[3], 0.0);
        // Out-of-range alpha index: untouched, no panic.
        let mut d = [0.5, 0.5];
        mix_premultiplied(&mut d, &[1.0, 1.0], 7, 0.5);
        assert_eq!(d, [0.5, 0.5]);
    }

    #[test]
    fn premultiplied_mix_at_full_weight_keeps_the_source_exactly() {
        let mut d = [67_108_864.0, 0.0, 0.0, 1.0];
        mix_premultiplied(&mut d, &[1.0, 0.0, 0.0, 1.0], 3, 1.0);
        assert_eq!(d, [1.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn premultiplied_mix_keeps_colour_at_tiny_alpha() {
        // Half of a barely-there 32-bit red over transparent black is still that red, not half of it.
        let mut d = [0.0, 0.0, 0.0, 0.0];
        mix_premultiplied(&mut d, &[1.0e6, 0.0, 0.0, 5.0e-7], 3, 0.5);
        assert_eq!(d, [1.0e6, 0.0, 0.0, 2.5e-7]);
    }

    #[test]
    fn premultiplied_mix_at_full_weight_keeps_a_tiny_source_alpha() {
        let mut d = [0.0, 0.0, 0.0, 1.0];
        mix_premultiplied(&mut d, &[1.0, 0.0, 0.0, 1.0e-8], 3, 1.0);
        assert_eq!(d, [1.0, 0.0, 0.0, 1.0e-8]);
    }

    #[test]
    fn footprint_stays_inside_the_tips_reach() {
        let radius = 10.5f32;
        for hardness in [1.0, 0.5, 0.0] {
            let dab = Dab::round(Point::new(32.0, 32.0), radius, 1.0);
            let fp = footprint(&dab, 0, hardness);
            let mut painted = 0usize;
            let mut farthest = 0.0f64;
            for y in fp.rect.y0..fp.rect.y1 {
                for x in fp.rect.x0..fp.rect.x1 {
                    let dist = ((x as f64 + 0.5 - dab.center.x).powi(2) + (y as f64 + 0.5 - dab.center.y).powi(2)).sqrt();
                    if fp.at(x, y) <= 0.0 {
                        continue;
                    }
                    painted += 1;
                    farthest = farthest.max(dist);
                    let reach = f64::from(crate::tip_reach(radius, hardness));
                    assert!(
                        dist < reach.max(radius as f64) + 0.5,
                        "hardness {hardness}: pixel ({x}, {y}) at {dist} px from \
                         the centre is painted past the Full Size ring of \
                         {radius} px"
                    );
                }
            }
            assert!(painted > 0, "hardness {hardness}: nothing painted");
            if hardness == 1.0 {
                assert!(
                    farthest > radius as f64,
                    "a hard tip painted only {farthest} px out, so the Full \
                     Size ring at {radius} px is never reached"
                );
            }
        }
    }

    #[test]
    fn a_dab_stroke_between_distant_points_is_refused_before_reading() {
        assert!(fits_dab_stroke_budget(Rect::new(0, 0, 4096, 4096), 4));
        assert!(!fits_dab_stroke_budget(Rect::new(0, 0, 300_000, 300_000), 1));
        assert!(!fits_dab_stroke_budget(Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX), usize::MAX));
        // Two small dabs 40000 px apart on both axes: a 1.6 Gpx working rectangle.
        let mut s = Surface::new(PixelFormat::GRAY8);
        let st = stroke(&[(0.0, 0.0), (40_000.0, 40_000.0)], 6.0, 1.0);
        let mut called = false;
        assert_eq!(apply_dab_stroke(&mut s, &st, None, false, 2, |_, _| called = true), Err(StrokeTooLarge));
        assert!(!called);
    }

    /// `apply_dab_stroke` as it was before #11135: an `orig` plane, a cloned working plane and
    /// the plane-based `mix_back`. Kept as the oracle for the banded commit.
    fn three_plane_apply_dab_stroke(
        target: &mut Surface,
        stroke: &Stroke,
        selection: Option<&Surface>,
        lock: bool,
        halo: i32,
        mut effect: impl FnMut(&mut Region, &Footprint),
    ) -> Rect {
        let ds = dabs(stroke);
        let ctx = crate::BrushContext::new(&stroke.brush);
        let bounds = ds.iter().fold(Rect::EMPTY, |r, d| r.union(&ctx.dab_rect(d, false)));
        let outer = Rect::new(bounds.x0 - halo, bounds.y0 - halo, bounds.x1 + halo, bounds.y1 + halo);
        let orig = Region::read(target, outer);
        let mut work = orig.clone();
        for (i, d) in ds.iter().enumerate() {
            effect(&mut work, &ctx.footprint(d, i));
        }
        mix_back(target, &orig, &work, bounds, stroke.brush.opacity, selection, lock);
        bounds
    }

    /// #11135: the banded commit paints what the three-plane one did, bit for bit, on a stroke
    /// whose bounds cross tile rows and columns at negative coordinates, over pixels partly in
    /// missing tiles (a non-zero default pixel), with a graded selection, at every depth.
    #[test]
    fn apply_dab_stroke_matches_the_three_plane_commit() {
        use photosplice_color::{ColorMode, SampleType};
        let lab16 = PixelFormat { mode: ColorMode::Lab, sample: SampleType::U16, alpha: true };
        let mut st = stroke(&[(-37.0, -251.0), (300.0, 513.0)], 24.0, 0.5);
        let mut sel = Surface::new(PixelFormat::GRAY8);
        let sel_rect = Rect::new(-60, -200, 150, 400);
        let sel_px: Vec<f32> =
            (sel_rect.y0..sel_rect.y1).flat_map(|y| (sel_rect.x0..sel_rect.x1).map(move |x| (x * 3 + y * 5).rem_euclid(17) as f32 / 16.0)).collect();
        sel.write_region(sel_rect, &sel_px);
        // Inverts each pixel towards `1 - v` by the dab's coverage.
        let invert = |w: &mut Region, fp: &Footprint| {
            let r = fp.rect.intersect(&w.rect);
            for y in r.y0..r.y1 {
                for x in r.x0..r.x1 {
                    let k = fp.at(x, y);
                    for v in w.px_mut(x, y) {
                        *v += (1.0 - 2.0 * *v) * k;
                    }
                }
            }
        };
        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F, PixelFormat::GRAYA8, PixelFormat::GRAY8, PixelFormat::CMYKA8, lab16] {
            let n = fmt.channels();
            let mut base = Surface::with_default(fmt, &vec![0.25; n]);
            // Painted only left of x = 200: the tiles right of it stay missing.
            let fill = Rect::new(-80, -300, 200, 560);
            let px: Vec<f32> = (fill.y0..fill.y1)
                .flat_map(|y| (fill.x0..fill.x1).flat_map(move |x| (0..n as i32).map(move |c| (x * 7 + y * 13 + c * 31).rem_euclid(101) as f32 / 100.0)))
                .collect();
            base.write_region(fill, &px);
            for (opacity, use_sel, lock) in [(1.0, false, false), (0.6, true, false), (0.6, true, true), (1.0, true, false)] {
                st.brush.opacity = opacity;
                let selection = if use_sel { Some(&sel) } else { None };
                let mut want = base.clone();
                let mut got = base.clone();
                let want_rect = three_plane_apply_dab_stroke(&mut want, &st, selection, lock, 3, invert);
                let got_rect = apply_dab_stroke(&mut got, &st, selection, lock, 3, invert).unwrap();
                assert_eq!(got_rect, want_rect);
                assert!(want_rect.y0 < -256 && want_rect.y1 > 512 && want_rect.x0 < 0 && want_rect.x1 > 256, "the stroke crosses tiles: {want_rect:?}");
                let all = Rect::new(want_rect.x0 - 2, want_rect.y0 - 2, want_rect.x1 + 2, want_rect.y1 + 2);
                let (w, g) = (want.read_region(all), got.read_region(all));
                assert!(w.iter().map(|v| v.to_bits()).eq(g.iter().map(|v| v.to_bits())), "{fmt:?} opacity {opacity} selection {use_sel} lock {lock}");
            }
        }
    }
}
