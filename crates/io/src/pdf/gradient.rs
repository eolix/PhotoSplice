//! Gradients as PDF shadings, laid out exactly as PhotoSplice's renderers draw them.
//!
//! Two renderers draw gradients: shape layers through `photosplice_vector::Paint` (colour stops,
//! laid out over the path's control bounds) and Gradient Fill layers through
//! `photosplice_compose::gradient_fill` (colour and opacity stops with midpoints, laid out over the
//! layer's frame, Linear and Reflected end points and Radial centres on whole pixels). The
//! geometry comes from the renderer itself (its gradient parameter at a few points, or its own
//! `gradient_layout` for Radial and Angle) rather than being re-derived, so the PDF follows
//! whatever the renderer does. Both ramps are piecewise linear in the parameter,
//! so sampling them at their breakpoints gives PDF stops that reproduce them exactly.
//!
//! Linear becomes an axial shading, Reflected an axial one twice as long with mirrored stops,
//! Radial a radial one, Angle a sweep. Diamond has no PDF shading: `None`, and the caller draws
//! the layer as an image.

use krilla::geom::Transform;
use krilla::num::NormalizedF32;
use krilla::paint::{LinearGradient, Paint, RadialGradient, SpreadMethod, Stop, SweepGradient};
use photosplice_doc::{Fill, GradientStyle};
use photosplice_geom::Rect;
use photosplice_vector::Paint as VPaint;

/// Where the parameter runs, in document pixels.
enum Layout {
    /// Linear parameter 0 at `p0`, 1 at `p1` (for Reflected: the reflected parameter is
    /// `|2 t − 1|` of this one).
    Axial { p0: [f64; 2], p1: [f64; 2] },
    /// Radial and Angle: the centre, the radius at t = 1 (Radial) and the start angle (Angle,
    /// degrees counter-clockwise from 3 o'clock, sweeping clockwise).
    Centred { c: [f64; 2], r: f64, angle: f64 },
}

/// The krilla paint of a shape layer's fill or stroke `f` (a gradient), as
/// `photosplice_vector::Paint::from_fill(f, bounds)` renders it.
pub(super) fn shape_paint(f: &Fill, bounds: (f64, f64, f64, f64), ink: &super::ink::Ink) -> Option<Paint> {
    let Fill::Gradient { stops, style, reverse, opacity_stops, midpoints, .. } = f else { return None };
    let real = VPaint::from_fill(f, bounds, bounds);
    // The renderer's parameter: its own paint with a black → white ramp, read in the red channel.
    let probe = |probe_style: GradientStyle| {
        let mut p = real.clone();
        if let VPaint::Gradient { stops, mids, opacity, style, reverse, .. } = &mut p {
            *stops = vec![(0.0, [0.0, 0.0, 0.0, 1.0]), (1.0, [1.0, 1.0, 1.0, 1.0])];
            mids.clear();
            opacity.clear();
            *style = probe_style;
            *reverse = false;
        }
        p
    };
    let c = [(bounds.0 + bounds.2) / 2.0, (bounds.1 + bounds.3) / 2.0];
    let layout = match style {
        GradientStyle::Linear | GradientStyle::Reflected => {
            let p = probe(GradientStyle::Linear);
            axial(|x, y| f64::from(p.at(x, y)[0]), c)?
        }
        GradientStyle::Radial | GradientStyle::Angle => {
            // The renderer's own layout (a Radial centred on a pixel, its radius on the grid).
            let VPaint::Gradient { angle, scale, offset, frame, .. } = &real else { return None };
            centred(*angle, *scale, *offset, *frame)
        }
        GradientStyle::Diamond => return None,
    };
    // Breakpoints: colour stops, the midpoints between them, opacity stops.
    let mut sorted: Vec<f32> = stops.iter().map(|s| s.0).collect();
    sorted.sort_by(f32::total_cmp);
    let mut at = sorted.clone();
    for (i, w) in sorted.windows(2).enumerate() {
        let m = midpoints.get(i).copied().unwrap_or(0.5).clamp(0.05, 0.95);
        at.push(w[0] + (w[1] - w[0]) * m);
    }
    at.extend(opacity_stops.iter().map(|s| s.0));
    at.extend([0.0, 1.0]);
    let samples = sample(&at, |t| real.sample(t));
    paint(*style, *reverse, layout, samples, ink)
}

/// The krilla paint of a Gradient Fill layer's fill `f`, laid out in `frame` (see
/// `photosplice_compose::fill_frame`), as `photosplice_compose::gradient_fill::render` draws it.
pub(super) fn fill_paint(f: &Fill, frame: Rect, ink: &super::ink::Ink) -> Option<Paint> {
    use photosplice_compose::{effects, fill_layout, gradient_fill};
    let Fill::Gradient { stops, angle, scale, style, reverse, opacity_stops, midpoints, offset, .. } = f else { return None };
    let layout = match style {
        GradientStyle::Linear | GradientStyle::Reflected => {
            // The renderer's own layout (whole-pixel end points), its parameter as Linear has it.
            let (a, s, o) = fill_layout::gradient_layout(*style, *angle, *scale, *offset, frame);
            let t = |x: f64, y: f64| f64::from(effects::gradient_t(GradientStyle::Linear, a, s, false, o, frame, x as f32, y as f32));
            let (h0, h1) = gradient_fill::handles(*style, a, s, o, frame);
            let mid = [f64::from(h0[0] + h1[0]) / 2.0, f64::from(h0[1] + h1[1]) / 2.0];
            axial(t, if *style == GradientStyle::Reflected { [f64::from(h0[0]), f64::from(h0[1])] } else { mid })?
        }
        GradientStyle::Radial | GradientStyle::Angle => {
            let (a, s, o) = fill_layout::gradient_layout(*style, *angle, *scale, *offset, frame);
            centred(a, s, o, frame)
        }
        GradientStyle::Diamond => return None,
    };
    let ramp = gradient_fill::Ramp::new(f)?;
    // Breakpoints: colour stops, the midpoints between them, opacity stops.
    let mut sorted: Vec<f32> = stops.iter().map(|s| s.0).collect();
    sorted.sort_by(f32::total_cmp);
    let mut at = sorted.clone();
    for (i, w) in sorted.windows(2).enumerate() {
        let m = midpoints.get(i).copied().unwrap_or(0.5).clamp(0.05, 0.95);
        at.push(w[0] + (w[1] - w[0]) * m);
    }
    at.extend(opacity_stops.iter().map(|s| s.0));
    at.extend([0.0, 1.0]);
    let samples = sample(&at, |t| ramp.sample(t));
    paint(*style, *reverse, layout, samples, ink)
}

/// The centred layout `photosplice_vector::gradient::gradient_t` draws for a Radial or Angle
/// gradient laid out (`gradient_layout`) as `angle`, `scale` and `offset` in `frame`: centred
/// `offset` off the frame's centre, a Radial reaching t = 1 at half the frame's norm × scale.
fn centred(angle: f32, scale: f32, offset: (f32, f32), frame: Rect) -> Layout {
    let (w, h) = (f64::from(frame.width().max(1)), f64::from(frame.height().max(1)));
    let c = [f64::from(frame.x0) + w / 2.0 + f64::from(offset.0) * w, f64::from(frame.y0) + h / 2.0 + f64::from(offset.1) * h];
    let (_, len) = photosplice_vector::gradient::gradient_units(angle, w as f32, h as f32);
    let r = f64::from(len) * f64::from(scale.max(1e-3)) / 2.0;
    Layout::Centred { c, r, angle: f64::from(angle) }
}

/// The axial layout of an affine parameter `t` (clamped to 0…1 by the renderer), read at points
/// around `c`, where it is inside that range.
fn axial(t: impl Fn(f64, f64) -> f64, c: [f64; 2]) -> Option<Layout> {
    // A step small enough to stay inside 0…1 for any gradient a pixel long or more.
    let d = 0.25;
    let t0 = t(c[0], c[1]);
    let (gx, gy) = ((t(c[0] + d, c[1]) - t(c[0] - d, c[1])) / (2.0 * d), (t(c[0], c[1] + d) - t(c[0], c[1] - d)) / (2.0 * d));
    let g2 = gx * gx + gy * gy;
    if !(g2.is_finite() && g2 > 1e-12) {
        return None;
    }
    // Along the gradient from `c`, the points where t is 0 and 1.
    let at = |v: f64| [c[0] + gx * (v - t0) / g2, c[1] + gy * (v - t0) / g2];
    Some(Layout::Axial { p0: at(0.0), p1: at(1.0) })
}

/// The ramp at `at` (sorted, deduplicated, inside 0…1).
fn sample(at: &[f32], f: impl Fn(f32) -> [f32; 4]) -> Vec<(f32, [f32; 4])> {
    let mut at: Vec<f32> = at.iter().map(|t| t.clamp(0.0, 1.0)).filter(|t| t.is_finite()).collect();
    at.sort_by(f32::total_cmp);
    at.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    at.into_iter().map(|t| (t, f(t))).collect()
}

fn paint(style: GradientStyle, reverse: bool, layout: Layout, mut samples: Vec<(f32, [f32; 4])>, ink: &super::ink::Ink) -> Option<Paint> {
    if reverse {
        samples = samples.into_iter().rev().map(|(t, c)| (1.0 - t, c)).collect();
    }
    let stops = |s: &[(f32, [f32; 4])]| -> Vec<Stop> { s.iter().map(|(t, c)| stop(*t, *c, ink)).collect() };
    let f = |v: f64| v as f32;
    Some(match (style, layout) {
        (GradientStyle::Linear, Layout::Axial { p0, p1 }) => {
            LinearGradient { x1: f(p0[0]), y1: f(p0[1]), x2: f(p1[0]), y2: f(p1[1]), transform: Transform::default(), spread_method: SpreadMethod::Pad, stops: stops(&samples), anti_alias: false }
                .into()
        }
        // Reflected: t = |2 u − 1| along the axial u, so each stop at q sits at (1 ∓ q) / 2.
        (GradientStyle::Reflected, Layout::Axial { p0, p1 }) => {
            let mut mirrored: Vec<(f32, [f32; 4])> = samples.iter().map(|(q, c)| ((1.0 - q) / 2.0, *c)).chain(samples.iter().map(|(q, c)| ((1.0 + q) / 2.0, *c))).collect();
            mirrored.sort_by(|a, b| a.0.total_cmp(&b.0));
            mirrored.dedup_by(|a, b| (a.0 - b.0).abs() < 1e-6);
            LinearGradient { x1: f(p0[0]), y1: f(p0[1]), x2: f(p1[0]), y2: f(p1[1]), transform: Transform::default(), spread_method: SpreadMethod::Pad, stops: stops(&mirrored), anti_alias: false }
                .into()
        }
        (GradientStyle::Radial, Layout::Centred { c, r, .. }) if r > 0.0 => RadialGradient {
            fx: f(c[0]),
            fy: f(c[1]),
            fr: 0.0,
            cx: f(c[0]),
            cy: f(c[1]),
            cr: f(r),
            transform: Transform::default(),
            spread_method: SpreadMethod::Pad,
            stops: stops(&samples),
            anti_alias: false,
        }
        .into(),
        // Angle: t runs clockwise on screen from the gradient's angle. krilla's sweep angles grow
        // from +x towards +y (clockwise on this y-down page) and pad outside start…end, so the
        // sweep runs 0…360 and is turned to start at the angle.
        (GradientStyle::Angle, Layout::Centred { c, angle, .. }) => SweepGradient {
            cx: f(c[0]),
            cy: f(c[1]),
            start_angle: 0.0,
            end_angle: 360.0,
            transform: Transform::from_rotate_at(f(-angle), f(c[0]), f(c[1])),
            spread_method: SpreadMethod::Pad,
            stops: stops(&samples),
            anti_alias: false,
        }
        .into(),
        _ => return None,
    })
}

fn stop(t: f32, c: [f32; 4], ink: &super::ink::Ink) -> Stop {
    Stop {
        offset: NormalizedF32::new(t.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ZERO),
        color: ink.rgb([c[0], c[1], c[2]]),
        opacity: NormalizedF32::new(c[3].clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE),
    }
}
