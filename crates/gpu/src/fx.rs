//! Effect maps on the GPU (`photosplice_compose::effects::build_maps`).
//!
//! Every enabled effect of a layer becomes a small *map program*: a chain of single-channel
//! fragment passes over the layer's effect region (shift, dilate, separable Gaussian blur, glow
//! ramp, bevel height and shading, contour, stroke band), each mirroring one step of the CPU
//! builders. Programs are pure functions of the effect settings and the global light.
//!
//! Inputs come from the CPU, computed by compose itself so they match it bit for bit: the
//! layer's **shape** (`compose::layer_shape`) and the **distance fields** of it that the effects
//! use (`compose::effects::distance_field`). Both are
//! computed per layer state and uploaded once, and only where the layer changed:
//!
//! - damage is the union of the layer's tiles whose copy-on-write `Arc` changed, so a brush dab
//!   recomputes one 256² tile of shape;
//! - a distance field is exact up to the distance its effects can use (beyond it every consumer
//!   saturates), so it is recomputed over the damage grown by that reach, from a window grown by
//!   the reach again; large windows split into bands computed in parallel, except the Euclidean
//!   fields (glows, chiselled bevels), which are one window that `distance_field` computes on all
//!   threads itself;
//! - each program re-runs only over the damage grown by its own reach, and only for effects
//!   whose settings changed; an unrelated edit (another layer, an adjustment, the effect's colour
//!   or opacity) reuses everything.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use photosplice_compose::effects::BevelPaint;
use photosplice_compose::effects::FieldKind;
use photosplice_doc::{
    Bevel, BevelStyle, BevelTechnique, Contour, Effect, GlobalLight, GlowSource, GlowTechnique, Layer, LayerContent, Pattern, StrokeFx, StrokePosition,
};
use photosplice_geom::{Rect, TileCoord};
use photosplice_raster::{Surface, Tile};

use crate::plan::{Kernel, stroke_widths};

/// Input of a map stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum In {
    /// The layer's alpha over the region.
    Shape,
    /// A distance field of the shape.
    Field(FieldKind),
    /// Output of stage `n`.
    Val(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct Stage {
    pub kernel: Kernel,
    pub a: Option<In>,
    pub b: Option<In>,
    /// Bound as `layer_tex` (the shape for `× shape` steps).
    pub s: Option<In>,
    /// LUT row 0 (blur weights, contour, sine profile).
    pub lut: Option<Arc<Vec<f32>>>,
    pub p0: [f32; 4],
    pub p1: [f32; 4],
    /// Pattern placement (`p3`: origin, rotation) and `p4` (inverse scale, tile size) for stages
    /// that sample `pattern` (bevel texture).
    pub p3: [f32; 4],
    pub p4: [f32; 4],
    pub pattern: Option<Pattern>,
    /// How far (px) the stage reads from its inputs around the output pixel.
    pub radius: i32,
    /// Final map index this stage writes (else a temporary).
    pub out: Option<usize>,
}

/// The passes building one effect's maps.
#[derive(Clone, Debug)]
pub(crate) struct MapProgram {
    /// Identity of the program (settings that change the maps; not colours or opacities).
    pub key: u64,
    pub maps: usize,
    pub stages: Vec<Stage>,
    /// Distance fields read, with the distance up to which each must be exact.
    pub fields: Vec<(FieldKind, i32)>,
}

/// How far a field value depends on the shape, for a field exact up to `reach`.
pub(crate) fn field_radius(kind: FieldKind, reach: i32) -> i32 {
    // The nearest seed lies within the reach (seeds may start up to 1 px in, at their sub-pixel
    // edge); stroke fields classify seeds by their 3×3 local coverage, one more pixel.
    let _ = kind;
    reach + 3
}

impl MapProgram {
    fn empty() -> Self {
        MapProgram { key: 0, maps: 0, stages: Vec::new(), fields: Vec::new() }
    }

    /// Per-stage output window for a shape damage rect `d` (all inside `region`): what each stage
    /// must recompute so every final map is exact over `d` grown by its reach. `field_reach`:
    /// the reach each field was computed with.
    pub fn windows(&self, d: Rect, region: Rect, field_reach: &dyn Fn(FieldKind) -> i32) -> Vec<Rect> {
        let n = self.stages.len();
        let reach = self.stage_reach(field_reach);
        let mut need = vec![Rect::EMPTY; n];
        for (i, s) in self.stages.iter().enumerate() {
            if s.out.is_some() {
                need[i] = d.inflate(reach[i]).intersect(&region);
            }
        }
        for i in (0..n).rev() {
            let w = need[i];
            if w.is_empty() {
                continue;
            }
            let s = &self.stages[i];
            for inp in [s.a, s.b, s.s].into_iter().flatten() {
                if let In::Val(k) = inp {
                    let grown = w.inflate(s.radius).intersect(&region);
                    need[k] = if need[k].is_empty() { grown } else { need[k].union(&grown) };
                }
            }
        }
        need
    }

    /// Per stage, how far (px) its output depends on the shape.
    fn stage_reach(&self, field_reach: &dyn Fn(FieldKind) -> i32) -> Vec<i32> {
        let mut reach: Vec<i32> = Vec::with_capacity(self.stages.len());
        for s in &self.stages {
            let of = |i: Option<In>| match i {
                Some(In::Val(k)) => reach.get(k).copied().unwrap_or(0),
                Some(In::Field(f)) => field_radius(f, field_reach(f)),
                _ => 0,
            };
            let r = of(s.a).max(of(s.b)).max(of(s.s)) + s.radius;
            reach.push(r);
        }
        reach
    }

    /// How far (px) any final map depends on the shape: maps computed over a window are exact
    /// at least this far inside it.
    pub fn reach(&self, field_reach: &dyn Fn(FieldKind) -> i32) -> i32 {
        self.stage_reach(field_reach).into_iter().zip(&self.stages).filter(|(_, s)| s.out.is_some()).map(|(r, _)| r).max().unwrap_or(0)
    }

    /// Physical temporary index per stage (None for final maps), reusing temporaries after
    /// their last read; returns (assignment, temporaries needed).
    pub fn temps(&self) -> (Vec<Option<usize>>, usize) {
        let n = self.stages.len();
        let mut last_use = vec![0usize; n];
        for (i, s) in self.stages.iter().enumerate() {
            for inp in [s.a, s.b, s.s].into_iter().flatten() {
                if let In::Val(k) = inp {
                    last_use[k] = last_use[k].max(i);
                }
            }
        }
        let mut free: Vec<usize> = Vec::new();
        let mut count = 0;
        let mut out = vec![None; n];
        let mut held: Vec<(usize, usize)> = Vec::new();
        for (i, (stage, slot)) in self.stages.iter().zip(out.iter_mut()).enumerate() {
            // Release temporaries whose last reader was before this stage.
            held.retain(|&(st, t)| {
                if last_use[st] < i {
                    free.push(t);
                    false
                } else {
                    true
                }
            });
            if stage.out.is_some() {
                continue;
            }
            let t = free.pop().unwrap_or_else(|| {
                count += 1;
                count - 1
            });
            *slot = Some(t);
            held.push((i, t));
        }
        (out, count)
    }
}

struct B {
    stages: Vec<Stage>,
    fields: Vec<(FieldKind, i32)>,
}

fn stage(kernel: Kernel, a: Option<In>, b: Option<In>, p0: [f32; 4], radius: i32) -> Stage {
    Stage { kernel, a, b, s: None, lut: None, p0, p1: [0.0; 4], p3: [0.0; 4], p4: [0.0; 4], pattern: None, radius, out: None }
}

impl B {
    fn push(&mut self, s: Stage) -> In {
        self.stages.push(s);
        In::Val(self.stages.len() - 1)
    }
    fn field(&mut self, kind: FieldKind, width: f32) -> In {
        self.fields.push((kind, reach_for(width)));
        In::Field(kind)
    }
    /// `Map::shifted` by whole pixels (`invert`: of `1 - a`); identity shifts of the plain map
    /// are skipped.
    fn shift(&mut self, src: In, dx: f32, dy: f32, outside: f32, invert: bool) -> In {
        if dx == 0.0 && dy == 0.0 && !invert {
            return src;
        }
        let r = dx.abs().max(dy.abs()) as i32;
        self.push(stage(Kernel::MShift, Some(src), None, [dx, dy, outside, f32::from(u8::from(invert))], r))
    }
    /// Where an anti-aliased contour reads its input (`effects::CONTOUR_AA_SHIFT`): `src` a third
    /// of a pixel up and left, when `on` and there is a contour lookup to read it.
    fn aa_shift(&mut self, src: In, on: bool, lut: Option<&Vec<f32>>) -> In {
        if !on || lut.is_none() {
            return src;
        }
        let k = -photosplice_compose::effects::CONTOUR_AA_SHIFT;
        self.push(stage(Kernel::MShift, Some(src), None, [k, k, 0.0, 0.0], 1))
    }
    /// `dilate(src, r)` given `dist_outside(src)`.
    fn dilate(&mut self, src: In, dist: In, r: f32) -> In {
        self.push(stage(Kernel::MDilate, Some(src), Some(dist), [r, 0.0, 0.0, 0.0], 0))
    }
    fn blur(&mut self, src: In, size: f32) -> In {
        let Some(k) = blur_kernel(size) else { return src };
        self.conv(src, k)
    }
    /// Separable convolution with a symmetric kernel `(radius, weights)` (two `MBlur` passes).
    fn conv(&mut self, src: In, (r, w): (i32, Vec<f32>)) -> In {
        if r <= 0 {
            return src;
        }
        let w = Arc::new(w);
        let mut h = stage(Kernel::MBlur, Some(src), None, [0.0, r as f32, 0.0, 0.0], r);
        h.lut = Some(w.clone());
        let h = self.push(h);
        let mut v = stage(Kernel::MBlur, Some(h), None, [1.0, r as f32, 0.0, 0.0], r);
        v.lut = Some(w);
        self.push(v)
    }
    /// `src` through a 0..1 lookup table (identity when `None`).
    fn lut_map(&mut self, src: In, lut: Option<Vec<f32>>) -> In {
        let Some(l) = lut else { return src };
        let mut s = stage(Kernel::MFinish, Some(src), None, [0.0, 0.0, 1.0, 0.0], 0);
        s.lut = Some(Arc::new(l));
        self.push(s)
    }
    fn finish(&mut self, a: In, b: Option<In>, invert: bool, contour: &Contour, times_shape: bool, out: usize) {
        self.finish_lut(a, b, invert, contour_lut(contour), times_shape, out);
    }
    /// A glow's last step: its contour over the Range, then (centre-source inner glows) the
    /// inverse, then × the shape when inner.
    fn finish_glow(&mut self, a: In, lut: Option<Vec<f32>>, inner: bool, center: bool) {
        let mut s =
            stage(Kernel::MFinish, Some(a), None, [0.0, if center { 2.0 } else { 0.0 }, f32::from(u8::from(lut.is_some())), f32::from(u8::from(inner))], 0);
        s.lut = lut.map(Arc::new);
        if inner {
            s.s = Some(In::Shape);
        }
        s.out = Some(0);
        self.stages.push(s);
    }

    fn finish_lut(&mut self, a: In, b: Option<In>, invert: bool, lut: Option<Vec<f32>>, times_shape: bool, out: usize) {
        let flag = |v: bool| f32::from(u8::from(v));
        let mut s = stage(Kernel::MFinish, Some(a), b, [flag(b.is_some()), flag(invert), flag(lut.is_some()), flag(times_shape)], 0);
        s.lut = lut.map(Arc::new);
        if times_shape {
            s.s = Some(In::Shape);
        }
        s.out = Some(out);
        self.stages.push(s);
    }
}

/// Distance up to which a field must be exact for a band / dilation of width `w`
/// (`clamp(w + 0.5 - d)`, with `d` up to 1.5 px beyond the pixel distance).
fn reach_for(w: f32) -> i32 {
    w.clamp(0.0, photosplice_compose::effects::MAX_REACH).ceil() as i32 + 2
}

/// `compose::effects::blur`'s kernel (a tent of the effect size): (radius, normalised weights),
/// or None when it is the identity.
pub(crate) fn blur_kernel(size: f32) -> Option<(i32, Vec<f32>)> {
    if !size.is_finite() {
        return None;
    }
    let k = photosplice_compose::effects::tent_kernel(size);
    (k.0 > 0).then_some(k)
}

fn contour_lut(c: &Contour) -> Option<Vec<f32>> {
    match c {
        Contour::Linear => None,
        Contour::Custom { points, corners, .. } => Some(photosplice_compose::adjust::contour_curve_lut(points, corners)),
    }
}

/// `compose::effects::offset`: shadow offset away from the light, whole pixels.
fn offset(angle: f32, distance: f32) -> (f32, f32) {
    let a = angle.to_radians();
    ((-a.cos() * distance).round(), (a.sin() * distance).round())
}

/// The map program of one enabled effect (`build_maps`), without pattern sources.
#[cfg(test)]
pub(crate) fn program(e: &Effect, light: &GlobalLight, vector_shape: bool) -> MapProgram {
    program_with(e, light, vector_shape, &[], (0.0, 0.0))
}

/// The map program of one enabled effect (`build_maps`); bevel textures tile `patterns` from
/// `anchor` (`effects::TextureCtx`).
pub(crate) fn program_with(e: &Effect, light: &GlobalLight, vector_shape: bool, patterns: &[Pattern], anchor: (f64, f64)) -> MapProgram {
    let mut b = B { stages: Vec::new(), fields: Vec::new() };
    let maps = match e {
        Effect::DropShadow(s) | Effect::InnerShadow(s) => {
            // shadow_map
            let inner = matches!(e, Effect::InnerShadow(_));
            let angle = if s.use_global_light { light.angle } else { s.angle };
            let (dx, dy) = offset(angle, s.distance);
            let src = b.shift(In::Shape, dx, dy, if inner { 1.0 } else { 0.0 }, inner);
            let (r, _) = photosplice_compose::effects::spread_split(s.size, s.spread);
            let mut m = src;
            if r > 0.0 {
                // dist_outside of the shifted map is the shifted field (integer offsets; shifted-in
                // pixels are far away for a drop shadow, inside for an inner shadow).
                let f = b.field(if inner { FieldKind::ChokeInside } else { FieldKind::StrokeOutside }, r);
                let d = if dx == 0.0 && dy == 0.0 {
                    f
                } else {
                    b.push(stage(Kernel::MShift, Some(f), None, [dx, dy, if inner { -0.5 } else { 1e10 }, 0.0], dx.abs().max(dy.abs()) as i32))
                };
                m = b.dilate(src, d, r);
            }
            // `¼ ½ ¼` at Size 1, as the CPU's `shadow_map`.
            let m = b.blur(m, photosplice_compose::effects::shadow_blur_width(s));
            let lut = contour_lut(&s.contour);
            let m = b.aa_shift(m, s.anti_alias, lut.as_ref());
            b.finish_lut(m, None, false, lut, inner, 0);
            1
        }
        Effect::OuterGlow(g) | Effect::InnerGlow(g) => {
            // glow_map
            let inner = matches!(e, Effect::InnerGlow(_));
            let center = inner && g.source == GlowSource::Center;
            match g.technique {
                GlowTechnique::Precise => {
                    // Inner glows measure inwards for either source (compose::effects::glow_map).
                    let d = b.field(if inner { FieldKind::StrokeInside } else { FieldKind::StrokeOutside }, g.size + 1.0);
                    let solid = (g.size * g.spread).floor();
                    let soft = (g.size + 1.0 - solid).max(1e-3);
                    let m = b.push(stage(Kernel::MGlow, Some(d), None, [solid, soft, 0.0, 0.5], 0));
                    let lut = photosplice_compose::effects::glow_paint_lut(g, inner);
                    let m = b.aa_shift(m, g.anti_alias, lut.as_ref());
                    b.finish_glow(m, lut, inner, center);
                }
                GlowTechnique::Softer => {
                    // Inner glows (edge, and centre as 1 - the edge result) spread 1 - alpha.
                    let src = if inner { b.shift(In::Shape, 0.0, 0.0, 0.0, true) } else { In::Shape };
                    let (r, _) = photosplice_compose::effects::spread_split(g.size, g.spread);
                    let mut m = src;
                    if r > 0.0 {
                        let d = b.field(if inner { FieldKind::ChokeInside } else { FieldKind::StrokeOutside }, r);
                        m = b.dilate(src, d, r);
                    }
                    let m = b.blur(m, photosplice_compose::effects::glow_blur_width(g, inner));
                    let lut = photosplice_compose::effects::glow_paint_lut(g, inner);
                    let m = b.aa_shift(m, g.anti_alias, lut.as_ref());
                    b.finish_glow(m, lut, inner, center);
                }
            }
            1
        }
        Effect::Satin(s) => {
            // satin_map
            let (dx, dy) = offset(s.angle, photosplice_compose::effects::satin_distance(s));
            let a = b.shift(In::Shape, dx, dy, 0.0, false);
            let k = photosplice_compose::effects::tent_kernel(photosplice_compose::effects::satin_blur_width(s));
            let a = b.conv(a, k.clone());
            let c = b.shift(In::Shape, -dx, -dy, 0.0, false);
            let c = b.conv(c, k);
            // The contour shapes each copy before the difference (compose::effects::satin_map).
            let lut = contour_lut(&s.contour);
            let a = b.aa_shift(a, s.anti_alias, lut.as_ref());
            let c = b.aa_shift(c, s.anti_alias, lut.as_ref());
            let a = b.lut_map(a, lut.clone());
            let c = b.lut_map(c, lut);
            b.finish(a, Some(c), s.invert, &Contour::Linear, true, 0);
            1
        }
        Effect::BevelEmboss(bv) => {
            // bevel_maps: height map (tent blur of the shape, or chiselled distance ramps), then
            // highlight / shadow shading inside and / or outside the shape.
            let g = photosplice_compose::effects::bevel_geom(bv);
            let size = bv.size.max(1.0);
            let paint = |p: BevelPaint| match p {
                BevelPaint::Outer => 0.0,
                BevelPaint::Both => 1.0,
                BevelPaint::Inner | BevelPaint::Stroke => 2.0,
            };
            let mut h = if bv.technique == BevelTechnique::Smooth {
                b.conv(In::Shape, photosplice_compose::effects::tent_kernel(g.width))
            } else {
                // The fields must reach past the longer ramp (outside: the size and 1.5 px).
                let reach = size.max(g.chisel[0]).max(g.chisel[1]) + 1.0;
                // The chamfer distances, to the binary edge for Chisel Soft
                // (compose::effects::bevel_height).
                let soft = bv.technique == BevelTechnique::ChiselSoft;
                let (kin, kout) = if soft { (FieldKind::ChiselSoftInside, FieldKind::ChiselSoftOutside) } else { (FieldKind::StrokeInside, FieldKind::StrokeOutside) };
                let din = b.field(kin, reach);
                let dout = b.field(kout, reach);
                let soft = f32::from(u8::from(soft));
                let mut st = stage(Kernel::MBevelH, Some(din), Some(dout), [paint(g.paint), g.chisel[0], g.chisel[1], soft], 0);
                st.s = Some(In::Shape);
                b.push(st)
            };
            if let Some(c) = &bv.contour {
                // Contour element: the height through the contour over its range.
                let lut = photosplice_compose::effects::bevel_contour_lut(c, bv);
                let mut st = stage(Kernel::MFinish, Some(h), None, [0.0, 0.0, 1.0, 0.0], 0);
                st.lut = Some(Arc::new(lut));
                h = b.push(st);
            }
            if let Some(t) = &bv.texture
                && let Some(pat) = photosplice_doc::pattern::find(patterns, &t.id, &t.name).filter(|p| p.is_paintable())
            {
                // Texture element (`effects::bevel_height`): luminance × depth / unit added.
                let unit = if bv.depth.abs() > 1e-6 { (g.depth / bv.depth).abs().max(1e-3) } else { g.width.max(1.0) };
                let pl = photosplice_compose::pattern::Placement::anchored(anchor, t.link, t.phase, t.scale, 0.0);
                let (origin, cs, inv) = pl.parts();
                let mut st = stage(Kernel::MBevelTex, Some(h), None, [t.depth / unit, f32::from(u8::from(t.invert)), 0.0, 0.0], 0);
                st.p3 = [origin.0 as f32, origin.1 as f32, cs.0 as f32, cs.1 as f32];
                st.p4 = [inv as f32, pat.width as f32, pat.height as f32, 0.0];
                st.pattern = Some(pat.clone());
                h = b.push(st);
            }
            let (angle, altitude) = if bv.use_global_light { (light.angle, light.altitude) } else { (bv.angle, bv.altitude) };
            let (sa, ca) = angle.to_radians().sin_cos();
            let (se, ce) = altitude.to_radians().sin_cos();
            let lut = contour_lut(&bv.gloss_contour).map(Arc::new);
            // Region (`fs_mbevelshade`): 0 inside (× alpha), 1 under the edge and outside, 4
            // inside at full strength. Emboss styles: the inside half, then the outside one
            // (pillow: facing the other way, its inside × alpha), composed when painted (`plan`).
            let passes: Vec<(f32, f32)> = match g.paint {
                BevelPaint::Inner | BevelPaint::Stroke => vec![(g.depth, 0.0)],
                BevelPaint::Outer => vec![(g.depth, 1.0)],
                // A pillow's inside is shaded × alpha like an inner bevel's (painted into the layer).
                BevelPaint::Both => vec![(g.depth, if g.pillow { 0.0 } else { 4.0 }), (if g.pillow { -g.depth } else { g.depth }, 1.0)],
            };
            let reach_past = photosplice_compose::effects::outer_reaches_past(&g, altitude);
            let region_eps = photosplice_compose::effects::bevel_region_eps(bv.technique, reach_past);
            // One shading step (`fs_mbevelshade`; p3.x: an outer bevel reaching a pixel past its
            // height, p3.y: its softened-bevel step, 0 = all in one, p3.z: the height that counts
            // as on the bevel).
            let shade = |a: In, bb: Option<In>, depth: f32, region: f32, which: f32, mode: f32| {
                let mut s = stage(Kernel::MBevelShade, Some(a), bb, [ca * ce, -sa * ce, se, se], 1);
                s.p1 = [depth, region, which, f32::from(u8::from(lut.is_some()))];
                s.p3 = [f32::from(u8::from(reach_past && region == 1.0)), mode, region_eps, 0.0];
                s.lut = lut.clone();
                s.s = Some(In::Shape);
                s
            };
            // Soften: a Smooth bevel's gloss output blurred, a chiselled one's height
            // (compose::effects::bevel_maps / bevel_height).
            let smooth = bv.technique == BevelTechnique::Smooth;
            if bv.soften >= 1.0 && !smooth {
                h = b.conv(h, photosplice_compose::effects::tent_kernel(bv.soften));
            }
            let soften = (bv.soften >= 1.0 && smooth).then(|| photosplice_compose::effects::tent_kernel(bv.soften));
            let mut out = 0;
            for (depth, region) in &passes {
                for which in [0.0, 1.0] {
                    let mut s = match &soften {
                        None => shade(h, None, *depth, *region, which, 0.0),
                        // Soften blurs the gloss's output (highlight less shadow), then the
                        // region applies (`bevel_maps`).
                        Some(k) => {
                            let raw = b.push(shade(h, None, *depth, *region, which, 1.0));
                            let blurred = b.conv(raw, k.clone());
                            shade(h, Some(blurred), *depth, *region, which, 2.0)
                        }
                    };
                    s.out = Some(out);
                    out += 1;
                    b.stages.push(s);
                }
            }
            out
        }
        Effect::Stroke(st) => {
            // composite_with_effects' stroke bands (maps 0 outside, 1 inside), held back on the
            // shape's partly covered edge pixels (`fs_mstroke`).
            let (in_w, out_w) = stroke_widths(st);
            if out_w > 0.0 {
                // The chamfer at every width, as the CPU (compose::effects::build_maps).
                let kind = if vector_shape { FieldKind::StrokeOutsideVectorChamfer } else { FieldKind::StrokeOutside };
                let d = b.field(kind, out_w);
                let mut s = stage(Kernel::MStroke, Some(d), None, [out_w, 0.0, in_w, 0.0], 0);
                s.s = Some(In::Shape);
                s.out = Some(0);
                b.stages.push(s);
            }
            if in_w > 0.0 {
                let d = b.field(FieldKind::StrokeBandInside, in_w);
                let mut s = stage(Kernel::MStroke, Some(d), None, [in_w, 1.0, out_w, 0.0], 0);
                s.s = Some(In::Shape);
                s.out = Some(1);
                b.stages.push(s);
            }
            2
        }
        Effect::ColorOverlay { .. } | Effect::GradientOverlay { .. } | Effect::PatternOverlay { .. } => return MapProgram::empty(),
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for s in &b.stages {
        (format!("{:?}", s.kernel), s.a, s.b, s.s, s.radius, s.out).hash(&mut h);
        for v in s.p0.iter().chain(&s.p1).chain(&s.p3).chain(&s.p4) {
            v.to_bits().hash(&mut h);
        }
        if let Some(p) = &s.pattern {
            (&p.id, &p.name, p.width, p.height).hash(&mut h);
            for (c, t) in p.surface.tiles() {
                (c.tx, c.ty, Arc::as_ptr(t) as usize).hash(&mut h);
            }
        }
        if let Some(l) = &s.lut {
            for v in l.iter() {
                v.to_bits().hash(&mut h);
            }
        }
    }
    (maps, &b.fields).hash(&mut h);
    MapProgram { key: h.finish() | 1, maps, stages: b.stages, fields: b.fields }
}

/// The map programs of a layer's enabled effects, in order (`build_maps`): Stroke Emboss reads
/// the layer's strokes; every other effect stands alone.
pub(crate) fn layer_programs(layer: &Layer, light: &GlobalLight, vector_shape: bool, patterns: &[Pattern], anchor: (f64, f64)) -> Vec<MapProgram> {
    let items: Vec<&Effect> = layer.effects.items.iter().filter(|e| e.enabled()).collect();
    let strokes: Vec<&StrokeFx> = items.iter().filter_map(|e| if let Effect::Stroke(st) = e { Some(st) } else { None }).collect();
    items
        .iter()
        .map(|e| match e {
            Effect::BevelEmboss(bv) if bv.style == BevelStyle::StrokeEmboss => stroke_emboss_program(bv, &strokes, light, patterns, anchor),
            _ => program_with(e, light, vector_shape, patterns, anchor),
        })
        .collect()
}

/// Stroke Emboss (`build_maps`): the shape's own bevel over the union of every enabled stroke.
/// Four maps, the inside highlight and shadow, then the outside ones: an emboss of the shape when
/// any stroke is centred, else an inner bevel inside and an outer bevel outside, each zero where
/// no stroke reaches. No strokes, no maps.
fn stroke_emboss_program(bv: &Bevel, strokes: &[&StrokeFx], light: &GlobalLight, patterns: &[Pattern], anchor: (f64, f64)) -> MapProgram {
    if strokes.is_empty() {
        return MapProgram::empty();
    }
    let mut b = B { stages: Vec::new(), fields: Vec::new() };
    // The strokes' union: inside the shape their widest inside band, outside it their widest
    // outside band (none when no stroke reaches outside, as the CPU has no outside field then).
    let widths: Vec<(f32, f32)> = strokes.iter().map(|st| stroke_widths(st)).collect();
    let band = |b: &mut B, kind: FieldKind, w: f32| {
        let f = b.field(kind, w);
        b.push(stage(Kernel::MStroke, Some(f), None, [w, -1.0, 0.0, 0.0], 0))
    };
    let union = |b: &mut B, kind: FieldKind, ws: &mut dyn Iterator<Item = f32>| {
        let mut acc: Option<In> = None;
        for w in ws {
            let v = band(b, kind, w);
            acc = Some(match acc {
                None => v,
                Some(prev) => b.push(stage(Kernel::MRing, Some(prev), Some(v), [0.0, 0.0, 0.0, 0.0], 0)),
            });
        }
        acc
    };
    let inner = union(&mut b, FieldKind::StrokeBandInside, &mut widths.iter().map(|w| w.0));
    let outer = if widths.iter().any(|w| w.1 > 0.0) { union(&mut b, FieldKind::StrokeOutside, &mut widths.iter().map(|w| w.1)) } else { None };
    let mut ring = stage(Kernel::MRing, inner, outer, [1.0, f32::from(u8::from(outer.is_some())), 0.0, 0.0], 0);
    ring.s = Some(In::Shape);
    let ring = b.push(ring);
    // The shading: whole bevel programs, their final maps made temporaries and gated by the ring.
    let styled = |style: BevelStyle| program_with(&Effect::BevelEmboss(Bevel { style, ..bv.clone() }), light, false, patterns, anchor);
    let center = strokes.iter().any(|st| st.position == StrokePosition::Center);
    let parts = if center { vec![styled(BevelStyle::Emboss)] } else { vec![styled(BevelStyle::InnerBevel), styled(BevelStyle::OuterBevel)] };
    let mut first = 0;
    for part in parts {
        let off = b.stages.len();
        let shift = |i: Option<In>| match i {
            Some(In::Val(k)) => Some(In::Val(k + off)),
            other => other,
        };
        let mut finals: Vec<(usize, In)> = Vec::new();
        for (k, mut st) in part.stages.into_iter().enumerate() {
            (st.a, st.b, st.s) = (shift(st.a), shift(st.b), shift(st.s));
            if let Some(o) = st.out.take() {
                finals.push((o, In::Val(off + k)));
            }
            b.stages.push(st);
        }
        b.fields.extend(part.fields);
        finals.sort_by_key(|(o, _)| *o);
        for (o, mut v) in finals {
            if center && o < 2 {
                // The emboss's inside half (full strength) × the shape's alpha, as an inner
                // bevel's, since the strokes take it relative to it (`build_maps`).
                let mut st = stage(Kernel::MFinish, Some(v), None, [0.0, 0.0, 0.0, 1.0], 0);
                st.s = Some(In::Shape);
                v = b.push(st);
            }
            let mut g = stage(Kernel::MRing, Some(v), Some(ring), [2.0, 0.0, 0.0, 0.0], 0);
            g.out = Some(first + o);
            b.stages.push(g);
        }
        first += part.maps;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    "stroke-emboss".hash(&mut h);
    for s in &b.stages {
        (format!("{:?}", s.kernel), s.a, s.b, s.s, s.radius, s.out).hash(&mut h);
        for v in s.p0.iter().chain(&s.p1).chain(&s.p3).chain(&s.p4) {
            v.to_bits().hash(&mut h);
        }
        if let Some(l) = &s.lut {
            for v in l.iter() {
                v.to_bits().hash(&mut h);
            }
        }
        if let Some(p) = &s.pattern {
            (&p.id, &p.name, p.width, p.height).hash(&mut h);
            for (c, t) in p.surface.tiles() {
                (c.tx, c.ty, Arc::as_ptr(t) as usize).hash(&mut h);
            }
        }
    }
    (first, &b.fields).hash(&mut h);
    MapProgram { key: h.finish() | 1, maps: first, stages: b.stages, fields: b.fields }
}

// ---------------------------------------------------------------------------------------------
// CPU inputs: shape and distance fields

/// Row-major crop of the region-sized `shape` to `r` (inside `region`).
fn crop(shape: &[f32], region: Rect, r: Rect) -> Vec<f32> {
    let sw = region.width() as usize;
    let mut out = Vec::with_capacity(r.width() as usize * r.height() as usize);
    for y in r.y0..r.y1 {
        let o = (y - region.y0) as usize * sw + (r.x0 - region.x0) as usize;
        out.extend_from_slice(&shape[o..o + r.width() as usize]);
    }
    out
}

/// Rows `[y0, y1)` of `r` split into bands of about `rows`.
fn bands(r: Rect, rows: i32) -> Vec<Rect> {
    let mut out = Vec::new();
    let mut y = r.y0;
    while y < r.y1 {
        out.push(Rect::new(r.x0, y, r.x1, (y + rows).min(r.y1)));
        y += rows;
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn par_map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync + Send) -> Vec<R> {
    use rayon::prelude::*;
    items.into_par_iter().map(f).collect()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn par_map<T, R>(items: Vec<T>, f: impl Fn(T) -> R) -> Vec<R> {
    items.into_iter().map(f).collect()
}

/// Band height for parallel field / shape computation.
const BAND: i32 = 128;

/// Field `kind` (exact up to `reach`) over `out` (inside `region`), computed from the
/// region-sized `shape`. Values within the reach depend only on the shape within
/// [`field_radius`], so a part is computed from a window grown by it.
pub(crate) fn field(kind: FieldKind, reach: i32, shape: &[f32], region: Rect, out: Rect) -> Vec<f32> {
    field_banded(kind, reach, shape, region, out, field_radius(kind, reach) + 1)
}

/// Whether `distance_field` spreads `kind` over threads itself, line by line: the exact Euclidean
/// fields of precise glows and chiselled bevels. Those are computed from one window; for the others
/// (the chamfer fields, a sequential sweep) the window is cut into bands that go in parallel. Without
/// threads (wasm) there is nothing to spread over, and bands keep the memory small.
fn threaded_inside(kind: FieldKind) -> bool {
    !cfg!(target_arch = "wasm32")
        && matches!(kind, FieldKind::Outside | FieldKind::Inside | FieldKind::BevelOutside)
}

/// [`field`] with the halo given (the tests shrink it to see that they notice).
///
/// A band needs a halo of [`field_radius`] rows, so at a large size most of what a band computes is its
/// halo, the bands only keep as many threads busy as there are bands, and threads inside a band would
/// pile onto those of the other bands. The Euclidean
/// fields run on all threads inside `distance_field`, from one window. That is also the window the CPU
/// compositor computes them from, so a rebuilt field is exactly the one it gives.
fn field_banded(kind: FieldKind, reach: i32, shape: &[f32], region: Rect, out: Rect, halo: i32) -> Vec<f32> {
    if threaded_inside(kind) {
        let win = out.inflate(halo).intersect(&region);
        if win.is_empty() {
            return Vec::new();
        }
        let f = photosplice_compose::effects::distance_field(kind, crop(shape, region, win), win.width() as usize, win.height() as usize, reach as f32);
        return if win == out { f } else { crop(&f, win, out) };
    }
    let parts = par_map(bands(out, BAND.max(halo)), |band| {
        let win = band.inflate(halo).intersect(&region);
        let f = photosplice_compose::effects::distance_field(kind, crop(shape, region, win), win.width() as usize, win.height() as usize, reach as f32);
        crop(&f, win, band)
    });
    parts.concat()
}

/// The layer's shape (`compose::layer_shape`) over `r`, in parallel bands.
pub(crate) fn shape(doc: &photosplice_doc::Document, layer: &Layer, r: Rect) -> Vec<f32> {
    if r.is_empty() {
        return Vec::new();
    }
    par_map(bands(r, BAND), |band| photosplice_compose::layer_shape(doc, layer, band)).concat()
}

/// Write `v` (row-major over `r`) into the region-sized `shape`.
pub(crate) fn paste(shape: &mut [f32], region: Rect, r: Rect, v: &[f32]) {
    let sw = region.width() as usize;
    let w = r.width() as usize;
    for (row, src) in v.chunks_exact(w).enumerate() {
        let o = (r.y0 - region.y0) as usize * sw + row * sw + (r.x0 - region.x0) as usize;
        shape[o..o + w].copy_from_slice(src);
    }
}

// ---------------------------------------------------------------------------------------------
// Shape identity and damage

/// A shape source's tiles by address: a [`std::sync::Weak`] reserves the address (so a new tile
/// can't reuse it and pass for unchanged) without keeping the pixels alive (#4530).
pub(crate) type Tiles = HashMap<TileCoord, std::sync::Weak<Tile>>;

pub(crate) fn snapshot(s: &Surface) -> Tiles {
    s.tiles().map(|(c, t)| (*c, Arc::downgrade(t))).collect()
}

/// Union of the tiles that differ between `old` and `s`.
pub(crate) fn damage(old: &Tiles, s: &Surface) -> Rect {
    let mut d = Rect::EMPTY;
    let mut add = |r: Rect| d = if d.is_empty() { r } else { d.union(&r) };
    for (c, t) in s.tiles() {
        if old.get(c).is_none_or(|o| !std::ptr::eq(o.as_ptr(), Arc::as_ptr(t))) {
            add(c.rect());
        }
    }
    for c in old.keys() {
        if s.tile(*c).is_none() {
            add(c.rect());
        }
    }
    d
}

/// The surfaces a non-group layer's shape is read from: (content, mask).
pub(crate) fn shape_sources(layer: &Layer) -> (Option<&Surface>, Option<&Surface>) {
    let content = match &layer.content {
        LayerContent::Fill(f) => layer.fill_cache.as_ref().filter(|c| c.fill == *f).map(|c| &c.surface),
        _ => layer.surface(),
    };
    let mask = layer.mask.as_ref().filter(|m| m.enabled).map(|m| &m.surface);
    (content, mask)
}

/// Everything a non-group layer's shape depends on except tile contents and position.
pub(crate) fn shape_key(layer: &Layer, canvas: Rect) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    layer.id.0.hash(&mut h);
    let (content, mask) = shape_sources(layer);
    match &layer.content {
        LayerContent::Fill(f) => {
            format!("{f:?}").hash(&mut h);
            let fr = photosplice_compose::fill_frame(layer, canvas);
            (fr.x0, fr.y0, fr.x1, fr.y1, content.is_some()).hash(&mut h);
        }
        // A filled shape's effect shape follows its outline (as drawn, under Align Edges) too,
        // and the fill's opacity says where its alpha stands in for it.
        LayerContent::Shape(sh) => {
            std::mem::discriminant(&layer.content).hash(&mut h);
            if photosplice_compose::effect_outline(layer).is_some() {
                format!("{:?}{:?}", sh.path, sh.fill).hash(&mut h);
                sh.align_edges.hash(&mut h);
                (canvas.x0, canvas.y0, canvas.x1, canvas.y1).hash(&mut h);
            }
        }
        other => std::mem::discriminant(other).hash(&mut h),
    }
    for s in [content, mask].into_iter().flatten() {
        format!("{:?}{:?}", s.format(), s.default_pixel()).hash(&mut h);
    }
    if let Some(m) = &layer.mask {
        (m.enabled, m.density.to_bits(), m.feather.to_bits()).hash(&mut h);
    }
    format!("{:?}", layer.vector_mask).hash(&mut h);
    h.finish()
}

/// Deep identity of a group (children, their pixels by tile pointer, settings). `pin` sees every
/// tile hashed, so a cache entry can reserve their addresses (see [`Tiles`]).
pub(crate) fn group_key(layer: &Layer, light: &GlobalLight, pin: &mut dyn FnMut(&Arc<Tile>)) -> u64 {
    type Pin<'a> = &'a mut dyn FnMut(&Arc<Tile>);
    fn surface_fp(s: &Surface, h: &mut std::collections::hash_map::DefaultHasher, pin: Pin) {
        format!("{:?}{:?}", s.format(), s.default_pixel()).hash(h);
        for (c, t) in s.tiles() {
            pin(t);
            (c.tx, c.ty, Arc::as_ptr(t) as usize).hash(h);
        }
    }
    fn walk(l: &Layer, h: &mut std::collections::hash_map::DefaultHasher, pin: Pin) {
        l.id.0.hash(h);
        (l.visible, l.clipped, l.opacity.to_bits(), l.fill_opacity.to_bits(), format!("{:?}", l.blend)).hash(h);
        match &l.content {
            LayerContent::Group(g) => {
                for c in &g.children {
                    walk(c, h, pin);
                }
            }
            LayerContent::Fill(f) => {
                format!("{f:?}").hash(h);
                if let Some(c) = &l.fill_cache {
                    surface_fp(&c.surface, h, pin);
                }
            }
            LayerContent::Adjustment(a) => format!("{a:?}").hash(h),
            _ => {
                if let Some(s) = l.surface() {
                    surface_fp(s, h, pin);
                }
            }
        }
        if let Some(m) = &l.mask {
            (m.enabled, m.density.to_bits(), m.feather.to_bits()).hash(h);
            surface_fp(&m.surface, h, pin);
        }
        format!("{:?}{:?}", l.vector_mask, l.effects).hash(h);
        h.write_u8(0xfe);
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (light.angle.to_bits(), light.altitude.to_bits()).hash(&mut h);
    match &layer.content {
        LayerContent::Group(g) => {
            for c in &g.children {
                walk(c, &mut h, pin);
            }
            if let Some(m) = &layer.mask {
                (m.enabled, m.density.to_bits(), m.feather.to_bits()).hash(&mut h);
                surface_fp(&m.surface, &mut h, pin);
            }
        }
        _ => walk(layer, &mut h, pin),
    }
    h.finish()
}

#[cfg(test)]
#[allow(clippy::unreachable)] // clippy.toml exempts unwrap/expect/panic in tests, not unreachable!
mod tests {
    use super::*;
    use photosplice_color::BlendMode;
    use photosplice_doc::FxCommon;

    #[test]
    fn programs_key_on_geometry_not_colour() {
        let light = GlobalLight::default();
        let Effect::DropShadow(mut s) = Effect::default_drop_shadow() else { unreachable!() };
        let a = program(&Effect::DropShadow(s.clone()), &light, false);
        s.color = photosplice_color::Color::rgb(1.0, 0.0, 0.0);
        s.common = FxCommon::new(BlendMode::Screen, 0.3);
        let b = program(&Effect::DropShadow(s.clone()), &light, false);
        assert_eq!(a.key, b.key);
        s.size += 1.0;
        assert_ne!(a.key, program(&Effect::DropShadow(s), &light, false).key);
    }

    #[test]
    fn windows_grow_by_reach_and_temps_are_reused() {
        let light = GlobalLight::default();
        let Effect::DropShadow(mut s) = Effect::default_drop_shadow() else { unreachable!() };
        s.spread = 0.5;
        let p = program(&Effect::DropShadow(s), &light, false);
        let region = Rect::new(-100, -100, 1000, 1000);
        let d = Rect::new(0, 0, 10, 10);
        let fr = |_| 5;
        let w = p.windows(d, region, &fr);
        let last = *w.last().unwrap();
        assert!(last.contains_rect(&d.inflate(7)), "{last:?}");
        // Earlier stages need at least as much as later ones read.
        assert!(w[0].width() >= last.width());
        let (t, n) = p.temps();
        assert!(n <= 3, "{n} temporaries for {} stages", p.stages.len());
        assert!(t.last().unwrap().is_none());
    }

    /// A distance field computed in bands from grown windows equals the whole-region field
    /// wherever it is within its reach (the property incremental updates rely on).
    #[test]
    fn banded_fields_match_whole_region_within_reach() {
        let region = Rect::new(-20, -10, 300, 290);
        let (w, h) = (region.width() as usize, region.height() as usize);
        let mut shape = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let (fx, fy) = (x as f32 - 150.0, y as f32 - 140.0);
                let r = (fx * fx + fy * fy).sqrt() + 8.0 * (fy * 0.07).sin() * (fx * 0.05).cos();
                shape[y * w + x] = (90.0 - r).clamp(0.0, 1.0) * if (x / 13 + y / 17) % 5 == 0 { 0.6 } else { 1.0 };
            }
        }
        for kind in [
            FieldKind::Outside,
            FieldKind::BevelOutside,
            FieldKind::Inside,
            FieldKind::ChokeInside,
            FieldKind::StrokeOutside,
            FieldKind::StrokeInside,
            FieldKind::StrokeBandInside,
            FieldKind::StrokeOutsideVectorChamfer,
            FieldKind::ChiselSoftInside,
            FieldKind::ChiselSoftOutside,
        ] {
            let reach = 9;
            let whole = photosplice_compose::effects::distance_field(kind, shape.clone(), w, h, reach as f32);
            let banded = field(kind, reach, &shape, region, region);
            let part = Rect::new(40, 30, 170, 120);
            let partial = field(kind, reach, &shape, region, part);
            for (i, (a, b)) in whole.iter().zip(&banded).enumerate() {
                if a.min(*b) < reach as f32 {
                    assert!((a - b).abs() < 1e-5, "{kind:?} at {i}: {a} vs {b}");
                }
            }
            for (i, b) in partial.iter().enumerate() {
                let (x, y) = (part.x0 + (i % part.width() as usize) as i32, part.y0 + (i / part.width() as usize) as i32);
                let a = whole[(y - region.y0) as usize * w + (x - region.x0) as usize];
                if a.min(*b) < reach as f32 {
                    assert!((a - b).abs() < 1e-5, "{kind:?} at ({x},{y}): {a} vs {b}");
                }
            }
        }
    }

    /// A stroke's outer edge is the 5 × 5 chamfer at every width (Reference's wide strokes are
    /// its polygon, compose::effects::build_maps); a shape layer's outline stroke takes the
    /// chamfer of its outline, the inside edge and the shadow / softer-glow spread the chamfer too.
    #[test]
    fn strokes_use_the_chamfer_at_every_width() {
        use photosplice_color::{BlendMode, Color};
        use photosplice_doc::{FxCommon, FxPaint, StrokeFx, StrokePosition};
        let light = GlobalLight::default();
        let stroke =
            |size, position| Effect::Stroke(StrokeFx { common: FxCommon::new(BlendMode::Normal, 1.0), size, position, paint: FxPaint::Color(Color::BLACK) });
        for size in [6.0, 40.0] {
            let raster = program(&stroke(size, StrokePosition::Outside), &light, false);
            assert!(raster.fields.iter().any(|(k, _)| *k == FieldKind::StrokeOutside), "{size}: {:?}", raster.fields);
            let vector = program(&stroke(size, StrokePosition::Outside), &light, true);
            assert!(vector.fields.iter().any(|(k, _)| *k == FieldKind::StrokeOutsideVectorChamfer), "{size}: {:?}", vector.fields);
        }
        let inner = program(&stroke(40.0, StrokePosition::Inside), &light, false);
        assert!(inner.fields.iter().any(|(k, _)| *k == FieldKind::StrokeBandInside), "{:?}", inner.fields);
        // The shadow / softer-glow spread is unchanged: still the chamfer.
        let Effect::DropShadow(mut s) = Effect::default_drop_shadow() else { unreachable!() };
        s.spread = 0.5;
        let shadow = program(&Effect::DropShadow(s), &light, false);
        assert!(shadow.fields.iter().any(|(k, _)| *k == FieldKind::StrokeOutside), "the shadow spread keeps the chamfer: {:?}", shadow.fields);
    }

    /// Cached shapes and group keys reserve tile addresses without keeping pixels (#4530):
    /// damage still tells a replaced tile from an unchanged one, and a dropped tile's pixels
    /// are freed although the entry remembers it.
    #[test]
    fn shape_tiles_and_group_pins_hold_addresses_not_pixels() {
        use photosplice_color::{ColorMode, PixelFormat, SampleType};
        let fmt = PixelFormat::new(ColorMode::Rgb, SampleType::U8, true);
        let mut s = Surface::new(fmt);
        // A ramp, so no two tiles share their pixels.
        for x in 0..600 {
            let v = x as f32 / 600.0;
            s.fill_rect(Rect::new(x, 0, x + 1, 300), &[v, 0.2, 0.9, 1.0]);
        }
        let first = s.tiles().find(|(c, _)| c.tx == 0 && c.ty == 0).map(|(_, t)| t.clone()).unwrap();
        assert_eq!(Arc::strong_count(&first), 2);
        let old = snapshot(&s);
        assert_eq!(Arc::strong_count(&first), 2, "the snapshot adds no strong reference");
        assert!(damage(&old, &s).is_empty());
        s.fill_rect(Rect::new(0, 0, 4, 4), &[0.0, 0.0, 0.0, 1.0]);
        let origin = s.tiles().map(|(c, _)| *c).find(|c| c.tx == 0 && c.ty == 0).unwrap();
        assert_eq!(damage(&old, &s), origin.rect(), "only the edited tile");
        drop(first);
        assert!(old.values().any(|w| w.strong_count() == 0), "the replaced tile's pixels are freed");

        let child = Layer::new("c", LayerContent::Raster(s));
        let n = child.surface().map_or(0, |s| s.tile_count());
        let group = Layer::group("g", vec![child]);
        let mut pins = Vec::new();
        let key = group_key(&group, &GlobalLight::default(), &mut |t| pins.push(Arc::downgrade(t)));
        assert_eq!(key, group_key(&group, &GlobalLight::default(), &mut |_| {}), "pinning doesn't change the key");
        assert_eq!(pins.len(), n);
        drop(group);
        assert!(pins.iter().all(|w| w.strong_count() == 0), "a group's pins keep none of its pixels");
    }

    /// The blur passes of one effect's map program: (radius, weights) of each `MBlur` stage.
    fn blurs(e: &Effect) -> Vec<(i32, Vec<f32>)> {
        program(e, &GlobalLight::default(), false)
            .stages
            .into_iter()
            .filter(|st| st.kernel == crate::plan::Kernel::MBlur)
            .map(|st| (st.radius, st.lut.map(|l| (*l).clone()).unwrap_or_default()))
            .collect()
    }

    /// Size 1 shadows, Softer glows (an Inner Glow from the Edge) and Satins convolve the
    /// `¼ ½ ¼` taps the CPU maps apply (Reference's measured Size 1 edge), where the width-1 tent
    /// was the identity and left no blur stage at all; a choked Size 1 shadow and a Center
    /// Inner Glow keep none, and a Size 6 inner shadow keeps its own tent.
    #[test]
    fn size_one_maps_convolve_the_cpus_kernel() {
        let quarter = (1, vec![0.25, 0.5, 0.25]);
        let Effect::DropShadow(mut s) = Effect::default_drop_shadow() else { unreachable!() };
        (s.distance, s.spread, s.size) = (0.0, 0.0, 1.0);
        assert_eq!(blurs(&Effect::InnerShadow(s.clone())), vec![quarter.clone(), quarter.clone()], "Size 1 inner shadow");
        assert_eq!(blurs(&Effect::DropShadow(s.clone())), vec![quarter.clone(), quarter.clone()], "Size 1 drop shadow");
        s.spread = 0.5;
        assert!(blurs(&Effect::InnerShadow(s.clone())).is_empty(), "a choked Size 1 inner shadow keeps its hard map");
        s.spread = 0.0;
        s.size = 6.0;
        let six = photosplice_compose::effects::tent_kernel(6.0);
        assert_eq!(blurs(&Effect::InnerShadow(s)), vec![six.clone(), six], "Size 6 stays on its tent");
        let g = photosplice_doc::Glow {
            common: FxCommon::new(BlendMode::Normal, 1.0),
            paint: photosplice_doc::FxPaint::Color(photosplice_color::Color::BLACK),
            technique: GlowTechnique::Softer,
            spread: 0.0,
            size: 1.0,
            contour: Contour::Linear,
            anti_alias: false,
            range: 0.5,
            jitter: 0.0,
            noise: 0.0,
            source: GlowSource::Edge,
        };
        assert_eq!(blurs(&Effect::InnerGlow(g.clone())), vec![quarter.clone(), quarter.clone()], "Size 1 inner glow");
        assert_eq!(blurs(&Effect::OuterGlow(g.clone())), vec![quarter.clone(), quarter.clone()], "Size 1 outer glow");
        assert!(blurs(&Effect::InnerGlow(photosplice_doc::Glow { source: GlowSource::Center, ..g })).is_empty(), "the Center source keeps its map");
        let satin = photosplice_doc::Satin {
            common: FxCommon::new(BlendMode::Normal, 1.0),
            color: photosplice_color::Color::BLACK,
            angle: 90.0,
            distance: 20.0,
            size: 1.0,
            contour: Contour::Linear,
            anti_alias: false,
            invert: false,
        };
        assert_eq!(blurs(&Effect::Satin(satin)), vec![quarter.clone(), quarter.clone(), quarter.clone(), quarter], "both Size 1 satin copies");
    }
}
