//! CMYK documents composited in CMYK, as Photoshop does.
//!
//! Photoshop blends a CMYK document channel by channel on its stored values (1 − ink), not on a
//! screen conversion: blending two layers' inks that way reproduces its merged CMYK image within
//! 1-3 levels for every separable mode (`photosplice-io` example `cmyk_probe` on psd-tools
//! `cmyk-blend-modes.psd`), while the same blends of their RGB conversions miss almost every
//! pixel. The working pixel here is `[1 − C, 1 − M, 1 − Y, 1 − K, alpha]` (straight alpha), and
//! the composite turns into screen RGB once, at the end, through the document's CMYK profile
//! (the caller's [`photosplice_color::convert::with_cmyk_space`] scope).
//!
//! Adjustments work on the inks too: Levels and Curves through their CMYK records, Invert,
//! Posterize and Brightness/Contrast through one curve for every ink, Threshold and Gradient Map
//! on the inks' own lightness ([`ink_lightness`]), Hue/Saturation and Color Balance on C, M, Y
//! as an RGB colour with K kept (Hue/Saturation holding each ink within 0..100 %), Photo Filter
//! through the profile's Lab, Colorize on the inks as a plain RGB colour separated back with
//! full black replacement, Selective Color on every ink, K included. Layer effects, gradients and
//! patterns reuse the RGB code twice, on stand-in colours ([`Projection`]): once with C, M, Y's
//! complements as R, G, B, once with K's in all three, so every separable blend is per ink. A layer this module doesn't composite in CMYK
//! yet (effects with non-separable modes or a bevel texture, Blend If, the other adjustments)
//! is an "RGB island": the RGB compositor
//! draws it over the backdrop's RGB conversion, and only the pixels it changed take the result
//! back, separated through the profile. Untouched pixels keep their exact inks.

use photosplice_color::ColorMode;
use photosplice_color::blend::BlendMode;
use photosplice_color::convert::{cmyk_to_rgb, rgb_to_cmyk};
use photosplice_doc::{Adjustment, Color, Fill, Layer, LayerContent};
use photosplice_geom::Rect;
use photosplice_raster::Surface;

use crate::{Buffer, Ctx};

/// `[1 − C, 1 − M, 1 − Y, 1 − K, alpha]`, straight alpha.
pub(crate) type Px = [f32; 5];

/// A CMYK working buffer (see [`Px`]).
pub(crate) struct CBuf {
    pub rect: Rect,
    pub px: Vec<Px>,
}

impl CBuf {
    pub(crate) fn transparent(rect: Rect) -> Self {
        CBuf { rect, px: vec![[0.0; 5]; rect.width() as usize * rect.height() as usize] }
    }
}

#[inline]
fn from_inks(c: [f32; 4], alpha: f32) -> Px {
    [1.0 - c[0], 1.0 - c[1], 1.0 - c[2], 1.0 - c[3], alpha]
}

#[inline]
fn inks(p: &Px) -> [f32; 4] {
    [1.0 - p[0], 1.0 - p[1], 1.0 - p[2], 1.0 - p[3]]
}

/// A screen colour separated through the document's profile.
#[inline]
fn from_rgba(p: [f32; 4]) -> Px {
    from_inks(rgb_to_cmyk([p[0], p[1], p[2]]), p[3])
}

/// The screen colour of a working pixel.
#[inline]
pub(crate) fn to_rgba(p: &Px) -> [f32; 4] {
    if p[4] <= 0.0 {
        return [0.0; 4];
    }
    let r = cmyk_to_rgb(inks(p));
    [r[0], r[1], r[2], p[4]]
}

/// A colour's inks: its own when it is defined in CMYK, else separated through the profile.
fn color_inks(c: &Color) -> [f32; 4] {
    if c.mode == ColorMode::Cmyk { c.c } else { rgb_to_cmyk(c.to_rgb()) }
}

/// Which inks the RGB machinery stands for during a projected pass: effects, gradients and
/// patterns are drawn twice, once with C, M, Y's complements as R, G, B and once with K's
/// complement in all three, so their separable blends come out per ink.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Projection {
    Off,
    Cmy,
    K,
}

thread_local! {
    static PROJECTION: std::cell::Cell<Projection> = const { std::cell::Cell::new(Projection::Off) };
}

fn project(p: Projection, inks: [f32; 4]) -> [f32; 3] {
    match p {
        Projection::Cmy => [1.0 - inks[0], 1.0 - inks[1], 1.0 - inks[2]],
        _ => [1.0 - inks[3]; 3],
    }
}

/// During a projected pass, a colour's stand-in (its inks); `None` otherwise.
pub(crate) fn project_color(c: &Color) -> Option<[f32; 3]> {
    match PROJECTION.with(std::cell::Cell::get) {
        Projection::Off => None,
        p => Some(project(p, color_inks(c))),
    }
}

/// During a projected pass, a screen colour's stand-in (separated through the profile).
pub(crate) fn project_rgb(rgb: [f32; 3]) -> [f32; 3] {
    match PROJECTION.with(std::cell::Cell::get) {
        Projection::Off => rgb,
        p => project(p, rgb_to_cmyk(rgb)),
    }
}

/// Runs `f` with projection `p` (restored afterwards).
fn projected<R>(p: Projection, f: impl FnOnce() -> R) -> R {
    let before = PROJECTION.with(|c| c.replace(p));
    let r = f();
    PROJECTION.with(|c| c.set(before));
    r
}

/// Runs `draw` (RGB machinery working on `buf`'s stand-in colours) in both projections and
/// joins the two results into inks; alpha comes from the C, M, Y pass (both passes agree).
fn two_passes(buf: &mut CBuf, draw: impl Fn(&mut Buffer)) {
    let pass = |p: Projection| {
        let mut b = Buffer {
            rect: buf.rect,
            px: buf.px.iter().map(|q| if p == Projection::Cmy { [q[0], q[1], q[2], q[4]] } else { [q[3], q[3], q[3], q[4]] }).collect(),
        };
        projected(p, || draw(&mut b));
        b
    };
    let (cmy, k) = (pass(Projection::Cmy), pass(Projection::K));
    for ((p, a), b) in buf.px.iter_mut().zip(&cmy.px).zip(&k.px) {
        *p = [a[0], a[1], a[2], b[0], a[3]];
    }
}

/// Whether `l`'s layer effects can be drawn in two projected passes: every enabled effect blends
/// with a separable mode, and no bevel texture (its height comes from the pattern's luminance).
fn effects_native(l: &Layer) -> bool {
    use photosplice_doc::Effect;
    // Masks that hide effects: drawn by the RGB compositor (an island).
    if crate::effects_unmasked(l).is_some() {
        return false;
    }
    l.effects.items.iter().filter(|e| e.enabled()).all(|e| match e {
        Effect::DropShadow(s) | Effect::InnerShadow(s) => s.common.blend.is_separable(),
        Effect::OuterGlow(g) | Effect::InnerGlow(g) => g.common.blend.is_separable(),
        Effect::Stroke(s) => s.common.blend.is_separable(),
        Effect::ColorOverlay { common, .. } | Effect::GradientOverlay { common, .. } | Effect::PatternOverlay { common, .. } => common.blend.is_separable(),
        Effect::Satin(s) => s.common.blend.is_separable(),
        Effect::BevelEmboss(b) => b.texture.is_none() && b.highlight.blend.is_separable() && b.shadow.blend.is_separable(),
    })
}

thread_local! {
    /// Knockout frames, as `knockout` keeps them for the RGB compositor: per group entered its
    /// starting backdrop and whether it is isolated, over the document's (Background or
    /// transparency). Empty when no layer knocks out.
    static KNOCKOUT: std::cell::RefCell<Vec<(Vec<Px>, Rect, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn ko_enter(start: &CBuf, isolated: bool) -> bool {
    KNOCKOUT.with(|k| {
        let mut k = k.borrow_mut();
        if k.is_empty() || k.len() >= 64 {
            return false;
        }
        k.push((start.px.clone(), start.rect, isolated));
        true
    })
}

fn ko_leave() {
    KNOCKOUT.with(|k| {
        k.borrow_mut().pop();
    });
}

/// What a knockout of `kind` reveals over `rect` (see `knockout::backdrop`).
fn ko_backdrop(kind: photosplice_doc::Knockout, rect: Rect) -> Option<CBuf> {
    use photosplice_doc::Knockout;
    KNOCKOUT.with(|k| {
        let k = k.borrow();
        let (px, r, _) = match kind {
            Knockout::None => return None,
            Knockout::Shallow => k.last(),
            Knockout::Deep => k.iter().rev().find(|f| f.2),
        }?;
        let mut out = CBuf::transparent(rect);
        let both = r.intersect(&rect);
        let (bw, ow) = (r.width() as usize, rect.width() as usize);
        for y in both.y0..both.y1 {
            for x in both.x0..both.x1 {
                let (i, o) = ((y - r.y0) as usize * bw + (x - r.x0) as usize, (y - rect.y0) as usize * ow + (x - rect.x0) as usize);
                if let (Some(s), Some(d)) = (px.get(i), out.px.get_mut(o)) {
                    *d = *s;
                }
            }
        }
        Some(out)
    })
}

/// `a` replaced by `b` over coverage `k` (premultiplied mix, straight-alpha buffers).
fn ko_mix(a: Px, b: Px, k: f32) -> Px {
    let k = k.clamp(0.0, 1.0);
    let (wa, wb) = (a[4] * (1.0 - k), b[4] * k);
    let alpha = wa + wb;
    if alpha <= 0.0 {
        return [0.0; 5];
    }
    let mut o = [0.0; 5];
    for c in 0..4 {
        o[c] = (a[c] * wa + b[c] * wb) / alpha;
    }
    o[4] = alpha;
    o
}

/// The composite of a document's `layers` over `rect` in CMYK (its knockout frame included).
pub(crate) fn composite_document(layers: &[Layer], rect: Rect, cx: &Ctx) -> CBuf {
    let ko = crate::knockout::any(layers, 0);
    if ko {
        let mut base = CBuf::transparent(rect);
        if let Some(bg) = crate::knockout::background(layers) {
            stack(std::slice::from_ref(bg), &mut base, cx);
        }
        KNOCKOUT.with(|k| k.borrow_mut().push((base.px, rect, true)));
    }
    let mut b = CBuf::transparent(rect);
    stack(layers, &mut b, cx);
    if ko {
        ko_leave();
    }
    b
}

/// The composite of `layers` over `rect` (transparent backdrop) in CMYK: an isolated group.
pub(crate) fn composite(layers: &[Layer], rect: Rect, cx: &Ctx) -> CBuf {
    let mut b = CBuf::transparent(rect);
    let ko = ko_enter(&b, true);
    stack(layers, &mut b, cx);
    if ko {
        ko_leave();
    }
    b
}

/// The composite of a document's `layers` over `rect` as screen RGB.
pub(crate) fn render(layers: &[Layer], rect: Rect, cx: &Ctx) -> Buffer {
    let c = composite_document(layers, rect, cx);
    Buffer { rect, px: c.px.iter().map(to_rgba).collect() }
}

/// Composite a sibling list (bottom → top) onto `backdrop`, as [`crate::composite_stack`].
fn stack(layers: &[Layer], backdrop: &mut CBuf, cx: &Ctx) {
    let mut i = 0;
    while i < layers.len() {
        let base = &layers[i];
        let mut j = i + 1;
        while j < layers.len() && layers[j].clipped && !base.clipped {
            j += 1;
        }
        let clipped = &layers[i + 1..j];
        if base.visible {
            layer(base, clipped, backdrop, cx);
            if let (LayerContent::Adjustment(_), Some(q)) = (&base.content, crate::adjustment_quantum(cx.depth)) {
                for p in &mut backdrop.px {
                    for v in p.iter_mut() {
                        *v = (*v * q + 0.5).floor() / q;
                    }
                }
            }
        }
        i = j.max(i + 1);
    }
}

/// Whether `l` is composited in CMYK here (else it is an RGB island). Clipped layers are decided
/// one by one when they are applied.
fn native(l: &Layer, clipped: &[Layer]) -> bool {
    let fx = crate::effects::has_effects(l);
    if fx && !effects_native(l) {
        return false;
    }
    let any_clipped = clipped.iter().any(|c| c.visible);
    match &l.content {
        LayerContent::Group(_) => !(l.blend == BlendMode::PassThrough && l.fill_opacity >= 1.0 && any_clipped),
        LayerContent::Adjustment(a) => native_adjustment(a),
        // A stroked shape keeps its vector stroke above clipped layers and interior effects
        // (`split_parts`).
        LayerContent::Shape(sh) => !(sh.stroke.is_some() && (any_clipped || fx)),
        _ => true,
    }
}

/// Adjustments evaluated on the inks: each ink's complement through a curve of its own (Levels
/// and Curves in their CMYK records) or the same curve for all four.
fn native_adjustment(a: &Adjustment) -> bool {
    use photosplice_doc::adjust::ToneSpace;
    matches!(
        a,
        Adjustment::Invert
            | Adjustment::Threshold { .. }
            | Adjustment::GradientMap { .. }
            | Adjustment::HueSaturation { .. }
            | Adjustment::ColorBalance { .. }
            | Adjustment::SelectiveColor { .. }
            | Adjustment::PhotoFilter { .. }
            | Adjustment::ChannelMixer { monochrome: false, .. }
            | Adjustment::Posterize { .. }
            | Adjustment::BrightnessContrast { .. }
            | Adjustment::Levels { space: ToneSpace::Cmyk, .. }
            | Adjustment::Curves { space: ToneSpace::Cmyk, .. }
    )
}

/// A pixel's lightness as Photoshop's CMYK adjustments measure it from the inks alone (no
/// profile): the complements of C, M, Y weighted 0.30 / 0.59 / 0.11, times 1 − K.
fn ink_lightness(p: &Px) -> f32 {
    (0.30 * p[0] + 0.59 * p[1] + 0.11 * p[2]) * p[3]
}

/// Inks at `t` along CMYK stops (sorted by position), linearly between neighbours.
fn ink_gradient(stops: &[(f32, [f32; 4])], t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    let Some(first) = stops.first() else { return [0.0; 4] };
    let i = stops.iter().rposition(|s| s.0 <= t).unwrap_or(0);
    let (a, b) = (stops.get(i).unwrap_or(first), stops.get(i + 1).unwrap_or(stops.get(i).unwrap_or(first)));
    let k = if b.0 > a.0 { (t - a.0) / (b.0 - a.0) } else { 0.0 };
    std::array::from_fn(|c| a.1[c] + (b.1[c] - a.1[c]) * k)
}

/// The four ink curves of a [`native_adjustment`] (on 1 − ink).
fn ink_luts(a: &Adjustment, cx: &Ctx) -> [Vec<f32>; 4] {
    if matches!(a, Adjustment::Levels { .. } | Adjustment::Curves { .. }) {
        return crate::adjust::tone_luts_depth(a, Some(cx.depth));
    }
    // Brightness/Contrast has its own ink curve: the legacy contrast pivots at 128 in ink, 127 of
    // 255 stored (Reference corpus cmyk16 brightness-contrast-legacy.psd).
    if let Adjustment::BrightnessContrast { brightness, contrast, legacy } = a {
        let row = crate::adjust::ink_brightness_contrast_lut(*brightness, *contrast, *legacy);
        return [row.clone(), row.clone(), row.clone(), row];
    }
    // One curve for every channel: the RGB adjustment sampled on a gray ramp.
    let n = crate::adjust::LUT_SIZE;
    let mut ramp = Buffer { rect: Rect::new(0, 0, n as i32, 1), px: (0..n).map(|k| [k as f32 / (n - 1) as f32; 4]).collect() };
    ramp.px.iter_mut().for_each(|p| p[3] = 1.0);
    crate::adjust::apply_depth(a, &mut ramp, cx.transfer, Some(cx.depth));
    let row: Vec<f32> = ramp.px.iter().map(|p| p[0]).collect();
    [row.clone(), row.clone(), row.clone(), row]
}

/// Applies a [`native_adjustment`] to every pixel's inks.
fn adjust(a: &Adjustment, buf: &mut CBuf, cx: &Ctx) {
    // Threshold: paper white or pure K black (Photoshop corpus `cmyk8/threshold-128.psd` has
    // only those two), split on the inks' own lightness, no profile involved: the complements of
    // C, M, Y weighted 0.30 / 0.59 / 0.11, times 1 − K, compared on the 8-bit grid. That splits
    // the file's 9216 pixels exactly at its level (`cmyk_probe` THRESH=1); screen luminance
    // misclassifies 100 of them.
    if let Adjustment::Threshold { level } = a {
        let t = (level * 255.0).round();
        for p in &mut buf.px {
            let white = (ink_lightness(p) * 255.0).round() >= t;
            let k = if white { 1.0 } else { 0.0 };
            p[..4].copy_from_slice(&[1.0, 1.0, 1.0, k]);
        }
        return;
    }
    // Selective Color on the inks themselves: each range's weight from the inks as a plain RGB
    // colour (complements times 1 − K), and its cyan, magenta, yellow and black percentages each
    // on their own ink, K included (Reference kit inks-selc-neutrals / -blacks: Neutrals Black
    // +5 % relative takes 30 % K alone to 30.9; Blacks −20 % takes 90 % K to 75.6).
    if let Adjustment::SelectiveColor { relative, adjustments } = a {
        use photosplice_color::convert::cmyk_to_rgb_naive;
        for p in &mut buf.px {
            let ink = inks(p);
            let w = crate::adjust::selective_color_weights(cmyk_to_rgb_naive(ink));
            let mut delta = [0.0f32; 4];
            for (r, wr) in w.iter().enumerate() {
                if *wr <= 0.0 {
                    continue;
                }
                let Some(adj) = adjustments.get(r) else { continue };
                for (i, d) in delta.iter_mut().enumerate() {
                    let pct = adj[i] / 100.0;
                    // Absolute moves the ink by the percentage, at most down to none or up to
                    // full (Reds Cyan −30 % takes 20 % cyan at weight 0.54 down by 10.8).
                    *d += wr * if *relative { (ink[i] * (1.0 + pct)).clamp(0.0, 1.0) - ink[i] } else { pct.clamp(-ink[i], 1.0 - ink[i]) };
                }
            }
            let out: [f32; 4] = std::array::from_fn(|i| (ink[i] + delta[i]).clamp(0.0, 1.0));
            p[..4].copy_from_slice(&[1.0 - out[0], 1.0 - out[1], 1.0 - out[2], 1.0 - out[3]]);
        }
        return;
    }
    // Colorize: the inks as a plain RGB colour (the complements times 1 − K, no profile),
    // colorized, and separated back with full black replacement (K = 1 − the largest channel).
    // Reference kit inks-hs-colorize: patches whose complements share an HSL lightness all land
    // on the same inks, and K comes out as the smallest of the separated inks.
    if let Adjustment::HueSaturation { colorize: true, .. } = a {
        use photosplice_color::convert::{cmyk_to_rgb_naive, rgb_to_cmyk_naive};
        let mut rgb = Buffer { rect: buf.rect, px: buf.px.iter().map(|p| { let c = cmyk_to_rgb_naive(inks(p)); [c[0], c[1], c[2], 1.0] }).collect() };
        crate::adjust::in_ink_space(|| crate::adjust::apply_depth(a, &mut rgb, cx.transfer, Some(cx.depth)));
        for (p, o) in buf.px.iter_mut().zip(&rgb.px) {
            let mut k = rgb_to_cmyk_naive([o[0], o[1], o[2]]);
            // Under 75 % black the coloured inks shrink with the light left: C, M, Y are the
            // chroma over max(1 − K, ¼), not over 1 − K (Reference kit inks-hs-colorize: 100 %
            // K comes out C 16 M 5, 90 % K C 46 M 16, where the plain separation gave 57 / 19).
            let scale = ((1.0 - k[3]) / 0.25).min(1.0);
            for v in &mut k[..3] {
                *v *= scale;
            }
            p[..4].copy_from_slice(&[1.0 - k[0], 1.0 - k[1], 1.0 - k[2], 1.0 - k[3]]);
        }
        return;
    }
    // Colour adjustments: C, M, Y's complements through the RGB adjustment as an RGB colour, K
    // untouched (Reference corpus cmyk8: K exact in every one; the others carry the residual
    // their RGB versions have; `cmyk_probe` ADJ=1).
    // Photo Filter: the inks' colour through the profile to Lab, its D50 XYZ scaled by the
    // filter, and separated back (black rebuilt as the profile does), both ways with black point
    // compensation, so the filter scales the colour above the profile's black, not above L* 0
    // (Reference kit cmyk8prof-pf-*, the same five settings through our embedded profile: mean
    // ink error 6.8–46 → 3.2–7.3 levels; without compensation dark colours lost black). Preserve
    // Luminosity then keeps the source's K and moves C, M, Y's complements together to the
    // source's luma (0.30 / 0.59 / 0.11, clipped as the Luminosity mode does; that kit: the
    // three offsets agree within 1.4–1.9 levels where nothing clips). Reference kit inks-pf-*:
    // the complements filtered as an RGB colour took 80 % cyan to 54 % and left a 70 % K grey's
    // K alone without it.
    if let Adjustment::PhotoFilter { color, density, preserve_luminosity } = a {
        use photosplice_color::convert::{cmyk_to_lab_bpc, lab_to_cmyk_bpc, lab_to_xyz, xyz_to_lab};
        let scale = crate::adjust::photo_filter_scale(*color, *density);
        for p in &mut buf.px {
            let ink = inks(p);
            let xyz = lab_to_xyz(cmyk_to_lab_bpc(ink));
            let mut out = lab_to_cmyk_bpc(xyz_to_lab(std::array::from_fn(|i| xyz[i] * scale[i])));
            if *preserve_luminosity {
                let src = [1.0 - ink[0], 1.0 - ink[1], 1.0 - ink[2]];
                let f = photosplice_color::blend::set_lum([1.0 - out[0], 1.0 - out[1], 1.0 - out[2]], photosplice_color::blend::lum(src));
                out = [1.0 - f[0], 1.0 - f[1], 1.0 - f[2], ink[3]];
            }
            p[..4].copy_from_slice(&std::array::from_fn::<f32, 4, _>(|i| 1.0 - out[i].clamp(0.0, 1.0)));
        }
        return;
    }
    if matches!(a, Adjustment::HueSaturation { .. } | Adjustment::ColorBalance { .. }) {
        let mut rgb = Buffer { rect: buf.rect, px: buf.px.iter().map(|p| [p[0], p[1], p[2], 1.0]).collect() };
        crate::adjust::in_ink_space(|| crate::adjust::apply_depth(a, &mut rgb, cx.transfer, Some(cx.depth)));
        for (p, o) in buf.px.iter_mut().zip(&rgb.px) {
            p[..3].copy_from_slice(&o[..3]);
        }
        return;
    }
    // Channel Mixer: each output ink a mix of the input inks plus a constant (Photoshop corpus
    // cmyk8/channel-mixer.psd: every ink within 0.0011); a mixer made here mixes the records
    // its RGB matrix stands for, as it is saved.
    if let Adjustment::ChannelMixer { matrix, cmyk, .. } = a {
        let m = cmyk.unwrap_or_else(|| photosplice_doc::adjust::cmyk_mixer_records(matrix));
        for p in &mut buf.px {
            let ink = inks(p);
            let out: [f32; 4] = std::array::from_fn(|o| (m[o][..4].iter().zip(&ink).map(|(k, v)| k * v).sum::<f32>() + m[o][4]).clamp(0.0, 1.0));
            p[..4].copy_from_slice(&[1.0 - out[0], 1.0 - out[1], 1.0 - out[2], 1.0 - out[3]]);
        }
        return;
    }
    if let Adjustment::GradientMap { stops, reverse, ink_stops, .. } = a {
        let stops = &crate::adjust::by_location(stops);
        for p in &mut buf.px {
            let mut t = ink_lightness(p);
            if *reverse {
                t = 1.0 - t;
            }
            // The file's CMYK stops interpolated in inks; else the RGB stops separated.
            let inks = if ink_stops.len() >= 2 { ink_gradient(ink_stops, t) } else { rgb_to_cmyk(crate::adjust::gradient(stops, t)) };
            p[..4].copy_from_slice(&[1.0 - inks[0], 1.0 - inks[1], 1.0 - inks[2], 1.0 - inks[3]]);
        }
        return;
    }
    let luts = ink_luts(a, cx);
    for p in &mut buf.px {
        for (v, t) in p.iter_mut().zip(&luts) {
            *v = crate::adjust::lut(t, *v);
        }
    }
}

fn layer(l: &Layer, clipped: &[Layer], backdrop: &mut CBuf, cx: &Ctx) {
    // Blend If on the inks, around the layer however it composites ([`blend_if`]).
    let before = (!l.blend_if.is_default()).then(|| backdrop.px.clone());
    if native(l, clipped) {
        layer_native(l, clipped, backdrop, cx);
    } else {
        island(backdrop, |rgb| crate::composite_layer(l, clipped, rgb, cx));
    }
    if let Some(before) = before {
        blend_if(l, &before, backdrop, cx);
    }
}

fn layer_native(l: &Layer, clipped: &[Layer], backdrop: &mut CBuf, cx: &Ctx) {
    // Channel restrictions (Blending Options › Channels: C, M, Y, K).
    let excluded = l.excluded_channels & 0xf;
    let before = (excluded != 0).then(|| backdrop.px.clone());
    match &l.content {
        LayerContent::Group(g) if g.artboard.is_some() => {
            if let Some(ab) = &g.artboard {
                artboard(l, ab, clipped, backdrop, cx);
            }
        }
        _ => plain(l, clipped, backdrop, cx),
    }
    if let Some(before) = before {
        for (p, b) in backdrop.px.iter_mut().zip(&before) {
            for c in (0..4).filter(|c| excluded & (1 << c) != 0) {
                p[c] = b[c];
            }
        }
    }
}

/// Blend If in a CMYK document (`crate::apply_blend_if` on inks): `out` (the backdrop with `l`
/// drawn) mixed back towards `before` by the weight of the layer's own stored C, M, Y, K and of
/// those beneath it (Reference kit 29: 255 = no ink, the same ramps as RGB; Gray from
/// `crate::blend_if_weight_levels`). An adjustment layer is judged by its result at full
/// strength.
fn blend_if(l: &Layer, before: &[Px], out: &mut CBuf, cx: &Ctx) {
    let rect = out.rect;
    let own = match &l.content {
        LayerContent::Adjustment(a) => {
            let mut adjusted = CBuf { rect, px: before.to_vec() };
            adjust(a, &mut adjusted, cx);
            Some(adjusted)
        }
        _ => content(l, rect, cx),
    };
    let step = crate::blend_if_step(cx.depth);
    let levels = |p: &Px| [0, 1, 2, 3].map(|c| crate::blend_if_level(p[c]));
    for (i, (p, b)) in out.px.iter_mut().zip(before).enumerate() {
        let this = match &own {
            Some(o) => o.px.get(i).filter(|q| q[4] > 0.0).map(levels),
            None => Some(levels(p)),
        };
        let under = Some(b).filter(|q| q[4] > 0.0).map(levels);
        let k = crate::blend_if_weight_levels(&l.blend_if, ColorMode::Cmyk, step, this, under);
        if k >= 1.0 {
            continue;
        }
        let (wa, wb) = (b[4] * (1.0 - k), p[4] * k);
        let alpha = wa + wb;
        *p = if alpha > 0.0 {
            let mut o = [0.0; 5];
            for c in 0..4 {
                o[c] = (b[c] * wa + p[c] * wb) / alpha;
            }
            o[4] = alpha;
            o
        } else {
            [0.0; 5]
        };
    }
}

/// An artboard: its background and the group, composited only inside the board (as
/// [`crate::composite_artboard`]).
fn artboard(l: &Layer, ab: &photosplice_doc::Artboard, clipped: &[Layer], backdrop: &mut CBuf, cx: &Ctx) {
    let board = ab.rect.intersect(&backdrop.rect);
    if board.is_empty() {
        return;
    }
    let (bw, w) = (board.width() as usize, backdrop.rect.width() as usize);
    let row0 = |y: i32| (y - backdrop.rect.y0) as usize * w + (board.x0 - backdrop.rect.x0) as usize;
    let mut sub = CBuf::transparent(board);
    for y in board.y0..board.y1 {
        let (o, so) = (row0(y), (y - board.y0) as usize * bw);
        sub.px[so..so + bw].copy_from_slice(&backdrop.px[o..o + bw]);
    }
    if let Some(bg) = ab.background.rgba() {
        let bg = from_rgba(bg);
        for p in &mut sub.px {
            *p = composite_px(BlendMode::Normal, *p, bg, 1.0);
        }
    }
    plain(l, clipped, &mut sub, cx);
    for y in board.y0..board.y1 {
        let (o, so) = (row0(y), (y - board.y0) as usize * bw);
        backdrop.px[o..o + bw].copy_from_slice(&sub.px[so..so + bw]);
    }
}

fn plain(l: &Layer, clipped: &[Layer], backdrop: &mut CBuf, cx: &Ctx) {
    let rect = backdrop.rect;
    if crate::empty_in(l, rect) {
        return;
    }
    let opacity = l.opacity * l.fill_opacity;
    match &l.content {
        // A pass-through group below 100 % fill of plain layers: each child's blend mixed towards
        // it laid Normal by the group's isolated alpha, then the whole by opacity × fill and the
        // mask, as on the RGB compositor (`passthrough_fill_mixes`).
        LayerContent::Group(g) if crate::passthrough_fill_mixes(l, clipped, photosplice_color::ColorMode::Cmyk) => {
            let before = backdrop.px.clone();
            let mut m = CBuf { rect, px: backdrop.px.clone() };
            let mut iso_a = vec![0.0f32; m.px.len()];
            for c in g.children.iter().filter(|c| c.visible) {
                let mut p = CBuf { rect, px: m.px.clone() };
                layer(c, &[], &mut p, cx);
                // The child alone: its content with its masks, at its opacity × fill.
                let Some(mut alone) = content(c, rect, cx) else { continue };
                let strength = if split_fill(c) { c.opacity } else { c.opacity * c.fill_opacity };
                for s in &mut alone.px {
                    s[4] *= strength;
                }
                let shares = !crate::passthrough_fill_plain(c.blend);
                for (((mp, pp), sp), ia) in m.px.iter_mut().zip(&p.px).zip(&alone.px).zip(iso_a.iter_mut()) {
                    *ia = *ia + sp[4] - *ia * sp[4];
                    let w = if shares { crate::passthrough_fill_share(*ia) } else { 0.0 };
                    // The child laid Normal over the running result, premultiplied.
                    let n: [f32; 4] = std::array::from_fn(|k| sp[k] * sp[4] + mp[k] * mp[4] * (1.0 - sp[4]));
                    let na = sp[4] + mp[4] * (1.0 - sp[4]);
                    let a = pp[4] * (1.0 - w) + na * w;
                    *mp = if a > 0.0 {
                        let mut o = [0.0; 5];
                        for k in 0..4 {
                            o[k] = (pp[k] * pp[4] * (1.0 - w) + n[k] * w) / a;
                        }
                        o[4] = a;
                        o
                    } else {
                        [0.0; 5]
                    };
                }
            }
            let mv = crate::mask_vals(l, rect, cx);
            for (i, (p, (a, b))) in backdrop.px.iter_mut().zip(before.iter().zip(&m.px)).enumerate() {
                let k = opacity * crate::mask_k(&mv, i);
                let (wa, wb) = (a[4] * (1.0 - k), b[4] * k);
                let alpha = wa + wb;
                *p = if alpha > 0.0 {
                    let mut o = [0.0; 5];
                    for c in 0..4 {
                        o[c] = (a[c] * wa + b[c] * wb) / alpha;
                    }
                    o[4] = alpha;
                    o
                } else {
                    [0.0; 5]
                };
            }
        }
        // Pass-through groups composite their children straight into the backdrop; below 100 %
        // fill one not mixed above renders isolated, like Normal (the arm below).
        LayerContent::Group(g) if l.blend == BlendMode::PassThrough && l.fill_opacity >= 1.0 && !crate::effects::has_effects(l) => {
            let needs_mix = opacity < 1.0 || l.mask.is_some() || l.vector_mask.is_some();
            let before = needs_mix.then(|| backdrop.px.clone());
            let ko = ko_enter(backdrop, false);
            stack(&g.children, backdrop, cx);
            if ko {
                ko_leave();
            }
            if let Some(before) = before {
                let mv = crate::mask_vals(l, rect, cx);
                for (i, (p, a)) in backdrop.px.iter_mut().zip(&before).enumerate() {
                    let k = opacity * crate::mask_k(&mv, i);
                    // Coverage mixes premultiplied colour; the buffer stays straight alpha.
                    let (wa, wb) = (a[4] * (1.0 - k), p[4] * k);
                    let alpha = wa + wb;
                    *p = if alpha > 0.0 {
                        let mut o = [0.0; 5];
                        for c in 0..4 {
                            o[c] = (a[c] * wa + p[c] * wb) / alpha;
                        }
                        o[4] = alpha;
                        o
                    } else {
                        [0.0; 5]
                    };
                }
            }
        }
        LayerContent::Adjustment(a) => {
            // Below 100% Fill the special eight take Fill inside the blend and Opacity as
            // coverage, as on the RGB compositor ([`crate::adjustment_fill`]).
            let (opacity, fill) = crate::adjustment_fill(l);
            if fill <= 0.0 {
                // Zero Fill is the backdrop: its inks stay exact.
                return;
            }
            let mut adjusted = CBuf { rect, px: backdrop.px.clone() };
            adjust(a, &mut adjusted, cx);
            for c in clipped.iter().filter(|c| c.visible) {
                atop(c, &mut adjusted, cx);
            }
            let mv = crate::mask_vals(l, rect, cx);
            let w = (rect.width() as usize).max(1);
            for (i, (b, a)) in backdrop.px.iter_mut().zip(&adjusted.px).enumerate() {
                let k = opacity * crate::mask_k(&mv, i);
                if k <= 0.0 {
                    continue;
                }
                if l.blend == BlendMode::Dissolve {
                    // As on the RGB compositor: opacity and mask are the chance a pixel takes the
                    // adjustment fully, by the same noise.
                    if dissolve_at(rect, w, i) < k {
                        *b = [a[0], a[1], a[2], a[3], b[4]];
                    }
                    continue;
                }
                let bl = blend_fill(l.blend, b, a, fill);
                for c in 0..4 {
                    b[c] += (bl[c] - b[c]) * k;
                }
            }
        }
        _ => {
            let Some(mut src) = content(l, rect, cx) else { return };
            let clip: Vec<&Layer> = clipped.iter().filter(|c| c.visible).collect();
            // Clipped layers take the base's shape, not its fill (as `crate::clip_into`).
            let separate = !clip.is_empty() && (l.fill_opacity < 1.0 || !l.blend_clipped);
            if !separate {
                for c in &clip {
                    atop(c, &mut src, cx);
                }
            }
            if crate::effects::has_effects(l) {
                // The RGB effects pipeline, drawn per ink in two projected passes: the content
                // and backdrop as their stand-ins, effect colours as theirs ([`project_color`]).
                let maps = crate::effect_maps(l, cx);
                let bounds = crate::effect_frame(l, cx.canvas);
                let content_in = |p: Projection| Buffer {
                    rect,
                    px: src.px.iter().map(|q| if p == Projection::Cmy { [q[0], q[1], q[2], q[4]] } else { [q[3], q[3], q[3], q[4]] }).collect(),
                };
                let (cmy, k) = (content_in(Projection::Cmy), content_in(Projection::K));
                two_passes(backdrop, |b| {
                    let content = if PROJECTION.with(std::cell::Cell::get) == Projection::Cmy { &cmy } else { &k };
                    crate::effects::composite_with_effects_prepared(l, content, b, &maps, bounds, cx.canvas, cx.patterns, None);
                });
                if separate {
                    let shape: Vec<f32> = src.px.iter().map(|p| p[4]).collect();
                    clip_into(&clip, backdrop, &shape, l.opacity, cx);
                }
                return;
            }
            // Knockout (see `knockout`): the shape first reveals what it knocks out to.
            if l.knockout != photosplice_doc::Knockout::None
                && let Some(kb) = ko_backdrop(l.knockout, rect)
            {
                for ((b, s), k) in backdrop.px.iter_mut().zip(&src.px).zip(&kb.px) {
                    *b = ko_mix(*b, *k, s[4] * l.opacity);
                }
            }
            if separate {
                let shape: Vec<f32> = src.px.iter().map(|p| p[4]).collect();
                if l.blend_clipped {
                    let mut group = CBuf::transparent(rect);
                    blend_into(&mut group, &src, BlendMode::Normal, l.fill_opacity);
                    clip_into(&clip, &mut group, &shape, 1.0, cx);
                    blend_into(backdrop, &group, l.blend, l.opacity);
                } else {
                    // Blend Clipped Layers as Group off: the base at full strength inside its
                    // shape, the clipped layers over it, all in by its alpha × opacity (as
                    // `crate::composite_layer_plain`).
                    let mut full = CBuf { rect, px: backdrop.px.clone() };
                    let opaque = CBuf { rect, px: src.px.iter().map(|p| [p[0], p[1], p[2], p[3], if p[4] > 0.0 { 1.0 } else { 0.0 }]).collect() };
                    blend_into(&mut full, &opaque, l.blend, l.fill_opacity);
                    for c in &clip {
                        layer(c, &[], &mut full, cx);
                    }
                    for ((b, f), s) in backdrop.px.iter_mut().zip(&full.px).zip(&shape) {
                        *b = ko_mix(*b, *f, s * l.opacity);
                    }
                }
                return;
            }
            if split_fill(l) {
                // Fill has faded the interior alone; the stroke keeps the layer's full strength.
                return blend_into(backdrop, &src, l.blend, l.opacity);
            }
            blend_layer_into(backdrop, &src, l, cx);
        }
    }
}

/// Composites each clipped layer onto `buf` as a layer of its own, keeping its change only
/// inside the base's `shape` (times `k`).
fn clip_into(clipped: &[&Layer], buf: &mut CBuf, shape: &[f32], k: f32, cx: &Ctx) {
    for c in clipped {
        let before = buf.px.clone();
        layer(c, &[], buf, cx);
        for ((p, b), s) in buf.px.iter_mut().zip(&before).zip(shape) {
            *p = ko_mix(*b, *p, s * k);
        }
    }
}

/// Whether `l` is a stroked shape whose Fill fades its interior alone
/// (`crate::split_layer_fill`); its [`content`] has then taken Fill, and it blends at Opacity.
/// A knockout keeps its own path (the stroke fades with Fill there, unmeasured).
fn split_fill(l: &Layer) -> bool {
    crate::split_layer_fill(l) && l.knockout == photosplice_doc::Knockout::None
}

/// A [`split_fill`] shape's interior faded by Fill with its vector stroke over it, in the
/// document's inks (Reference 2022, CMYK Inside and Outside strokes at Fill 0 and 50 %: the
/// stroke stays 100 % K).
fn split_shape_content(l: &Layer, rect: Rect, cx: &Ctx) -> Option<CBuf> {
    let LayerContent::Shape(sh) = &l.content else { return None };
    let (fill, stroke) = crate::shape_split::split_cmyk(sh, cx.canvas, cx.depth, crate::shape_patterns(cx, l))?;
    let (fill, stroke) = (from_surface(&fill, rect), from_surface(&stroke, rect));
    let k = l.fill_opacity.clamp(0.0, 1.0);
    let px = fill
        .px
        .iter()
        .zip(&stroke.px)
        .map(|(f, s)| {
            let mut f = *f;
            f[4] *= k;
            composite_px(BlendMode::Normal, f, *s, 1.0)
        })
        .collect();
    Some(CBuf { rect, px })
}

/// A layer's own content (masks applied, not yet blended) in CMYK; `None` for adjustments.
fn content(l: &Layer, rect: Rect, cx: &Ctx) -> Option<CBuf> {
    let split = split_fill(l).then(|| split_shape_content(l, rect, cx)).flatten();
    let mut buf = match (&l.content, split) {
        (_, Some(split)) => split,
        (LayerContent::Group(g), None) => composite(&g.children, rect, cx),
        (LayerContent::Fill(f), None) => match &l.fill_cache {
            // Photoshop's own rendering, valid while the fill is unchanged.
            Some(c) if c.fill == *f => from_surface(&c.surface, rect),
            _ => fill(l, f, rect, cx),
        },
        (LayerContent::Adjustment(_), None) => return None,
        (_, None) => match l.surface() {
            Some(s) => from_surface(s, rect),
            None => CBuf::transparent(rect),
        },
    };
    if let Some(m) = crate::mask_vals(l, rect, cx) {
        for (p, k) in buf.px.iter_mut().zip(&m) {
            p[4] *= k;
        }
    }
    Some(buf)
}

/// A surface's pixels over `rect`: CMYK ones as they are, others separated through the profile.
fn from_surface(s: &Surface, rect: Rect) -> CBuf {
    let fmt = s.format();
    if fmt.mode != ColorMode::Cmyk {
        let rgb = crate::surface_to_buffer(s, rect);
        return CBuf { rect, px: rgb.px.into_iter().map(from_rgba).collect() };
    }
    let mut vals = Vec::new();
    s.read_region_into(rect, &mut vals);
    let n = s.channels().max(1);
    let px = vals
        .chunks_exact(n)
        .map(|v| {
            let ink = |i: usize| v.get(i).copied().unwrap_or(0.0);
            let a = if fmt.alpha { v.get(4).copied().unwrap_or(1.0) } else { 1.0 };
            from_inks([ink(0), ink(1), ink(2), ink(3)], a)
        })
        .collect();
    CBuf { rect, px }
}

/// An edited fill layer: a solid colour in its own inks; gradients interpolated in inks and
/// patterns separated (two projected renders).
fn fill(l: &Layer, f: &Fill, rect: Rect, cx: &Ctx) -> CBuf {
    fill_in(l, f, rect, cx.canvas, cx.patterns)
}

/// [`fill`] with the canvas and patterns given apart from a render context.
pub(crate) fn fill_in(l: &Layer, f: &Fill, rect: Rect, canvas: Rect, patterns: &crate::pattern::PreparedPatterns<'_>) -> CBuf {
    if let Fill::Solid(c) = f {
        let p = from_inks(color_inks(c), c.alpha);
        return CBuf { rect, px: vec![p; rect.width() as usize * rect.height() as usize] };
    }
    // Gradients interpolate their stops' inks and patterns separate their pixels: one
    // projected render per ink group.
    let frame = crate::fill_frame(l, canvas);
    let mut buf = CBuf::transparent(rect);
    let anchor = crate::fill_pattern_anchor(l, frame);
    two_passes(&mut buf, |b| *b = crate::render_fill(f, rect, frame, anchor, patterns));
    buf
}

/// Composites a clipped layer onto its base `base` (as if opaque, keeping the base's alpha), with
/// its Blend If ([`blend_if`]).
fn atop(l: &Layer, base: &mut CBuf, cx: &Ctx) {
    let before = (!l.blend_if.is_default()).then(|| base.px.clone());
    atop_plain(l, base, cx);
    if let Some(before) = before {
        blend_if(l, &before, base, cx);
    }
}

fn atop_plain(l: &Layer, base: &mut CBuf, cx: &Ctx) {
    let rect = base.rect;
    if !native(l, &[]) || crate::effects::has_effects(l) {
        island(base, |rgb| crate::composite_atop(l, rgb, cx));
        return;
    }
    let opacity = l.opacity * l.fill_opacity;
    if let LayerContent::Adjustment(a) = &l.content {
        // Clipped, the special eight take Fill inside the blend too (as `crate::composite_atop_any`).
        let (opacity, fill) = crate::adjustment_fill(l);
        if fill <= 0.0 {
            return;
        }
        let mut adjusted = CBuf { rect, px: base.px.clone() };
        adjust(a, &mut adjusted, cx);
        let mv = crate::mask_vals(l, rect, cx);
        let w = (rect.width() as usize).max(1);
        for (i, (p, a)) in base.px.iter_mut().zip(&adjusted.px).enumerate() {
            let k = opacity * crate::mask_k(&mv, i);
            if l.blend == BlendMode::Dissolve {
                // The adjusted pixel or the base, as for an unclipped adjustment.
                if k > 0.0 && dissolve_at(rect, w, i) < k {
                    *p = [a[0], a[1], a[2], a[3], p[4]];
                }
                continue;
            }
            let bl = blend_fill(l.blend, p, a, fill);
            for c in 0..4 {
                p[c] += (bl[c] - p[c]) * k;
            }
        }
        return;
    }
    let Some(src) = content(l, rect, cx) else { return };
    let w = (rect.width() as usize).max(1);
    // With Transparency Shapes Layer off the special eight take the layer's own alpha as Fill too,
    // as unclipped ([`blend_layer_into`]) and as clipped RGB (`crate::composite_atop_any`).
    // A split shape has taken Fill already and blends its stroke in full, as unclipped.
    let split = split_fill(l);
    let opacity = if split { l.opacity } else { opacity };
    let alpha_as_fill = !split && !l.transparency_shapes && crate::psblend::fill_is_special(l.blend);
    let mv = alpha_as_fill.then(|| crate::mask_vals(l, rect, cx)).flatten();
    let layer_fill = l.fill_opacity.clamp(0.0, 1.0);
    for (i, (p, s)) in base.px.iter_mut().zip(&src.px).enumerate() {
        let alpha = p[4];
        if alpha <= 0.0 {
            continue;
        }
        let (s, f) = if alpha_as_fill {
            // `src` carries alpha × masks; split them again.
            let m = mv.as_ref().map_or(1.0, |v| v.get(i).copied().unwrap_or(1.0));
            if m <= 0.0 || s[4] <= 0.0 {
                continue;
            }
            ([s[0], s[1], s[2], s[3], m], layer_fill * (s[4] / m).clamp(0.0, 1.0))
        } else {
            (*s, if split { 1.0 } else { l.fill_opacity })
        };
        if l.blend == BlendMode::Dissolve {
            // As on the RGB compositor: the base keeps its alpha and each pixel takes the clipped
            // layer fully or not at all, by the same noise.
            if dissolve_at(rect, w, i) < s[4] * opacity {
                *p = [s[0], s[1], s[2], s[3], alpha];
            }
            continue;
        }
        let mut opaque = *p;
        opaque[4] = 1.0;
        // The special eight take Fill inside the blend here too (Reference, clipped at Fill 40%).
        let mut r = composite_px_fill(l.blend, opaque, s, l.opacity, f);
        r[4] = alpha;
        *p = r;
    }
}

/// [`crate::dissolve_noise`] at pixel `i` of a row-major buffer over `rect`, `w` pixels wide.
fn dissolve_at(rect: Rect, w: usize, i: usize) -> f32 {
    let x = rect.x0.saturating_add(i32::try_from(i % w).unwrap_or(i32::MAX));
    let y = rect.y0.saturating_add(i32::try_from(i / w).unwrap_or(i32::MAX));
    crate::dissolve_noise(x, y)
}

/// `l`'s masked content `src` blended into the backdrop with its own mode, Opacity and Fill, as
/// `crate::blend_layer_into`: below 100% Fill the special eight ([`crate::psblend::fill_is_special`])
/// take Fill inside the blend ([`composite_px_fill`]) and, with Transparency Shapes Layer off,
/// the content's own alpha as Fill too, covering the backdrop with Opacity × masks.
fn blend_layer_into(backdrop: &mut CBuf, src: &CBuf, l: &Layer, cx: &Ctx) {
    let (mode, opacity, fill) = (l.blend, l.opacity, l.fill_opacity.clamp(0.0, 1.0));
    if !crate::psblend::fill_is_special(mode) || (fill >= 1.0 && l.transparency_shapes) {
        return blend_into(backdrop, src, mode, opacity * fill);
    }
    let mv = (!l.transparency_shapes).then(|| crate::mask_vals(l, backdrop.rect, cx)).flatten();
    for (i, (b, s)) in backdrop.px.iter_mut().zip(&src.px).enumerate() {
        if s[4] <= 0.0 {
            continue;
        }
        if l.transparency_shapes {
            *b = composite_px_fill(mode, *b, *s, opacity, fill);
            continue;
        }
        // `src` carries alpha × masks; split them again.
        let m = mv.as_ref().map_or(1.0, |v| v.get(i).copied().unwrap_or(1.0));
        if m <= 0.0 {
            continue;
        }
        let alpha = (s[4] / m).clamp(0.0, 1.0);
        *b = composite_px_fill(mode, *b, [s[0], s[1], s[2], s[3], m], opacity, fill * alpha);
    }
}

/// [`composite_px`] for a layer with separate `opacity` and `fill`, as `psblend::composite_fill`
/// on each ink's complement: for the special eight below 100% Fill the source blends at full
/// strength pulled toward the mode's neutral colour ([`blend_fill`]) with Opacity as its coverage
/// over the backdrop; over transparency Fill stays coverage. Other modes take both as coverage.
pub(crate) fn composite_px_fill(mode: BlendMode, b: Px, s: Px, opacity: f32, fill: f32) -> Px {
    let f = fill.clamp(0.0, 1.0);
    if f >= 1.0 || !crate::psblend::fill_is_special(mode) {
        return composite_px(mode, b, s, opacity * f);
    }
    let ab = b[4];
    let over = s[4] * opacity;
    let alone = over * f;
    if over <= 0.0 || f <= 0.0 {
        // Zero Fill is the backdrop (the blend is neutral, no coverage over transparency): its
        // inks stay exact.
        return b;
    }
    let ao = ab + (1.0 - ab) * alone;
    if ao <= 0.0 {
        return [0.0; 5];
    }
    let bl = blend_fill(mode, &b, &s, f);
    let (wb, wbs, ws) = (ab * (1.0 - over) / ao, ab * over / ao, (1.0 - ab) * alone / ao);
    let mut out = [0.0; 5];
    for c in 0..4 {
        out[c] = wb * b[c] + wbs * bl[c] + ws * s[c];
    }
    out[4] = ao;
    out
}

/// Blends an isolated layer buffer into the backdrop.
fn blend_into(backdrop: &mut CBuf, src: &CBuf, mode: BlendMode, opacity: f32) {
    let rect = backdrop.rect;
    let w = rect.width().max(1) as usize;
    for (i, (b, s)) in backdrop.px.iter_mut().zip(&src.px).enumerate() {
        if s[4] <= 0.0 {
            continue;
        }
        if mode == BlendMode::Dissolve {
            let (x, y) = (rect.x0 + (i % w) as i32, rect.y0 + (i / w) as i32);
            let mut s = *s;
            s[4] = if crate::dissolve_noise(x, y) < s[4] * opacity { 1.0 } else { 0.0 };
            *b = composite_px(BlendMode::Normal, *b, s, 1.0);
            continue;
        }
        *b = composite_px(mode, *b, *s, opacity);
    }
}

/// `B(Cb, Cs)` on the four inks' complements. Separable modes blend each on its own. The
/// non-separable ones (Hue, Saturation, Color, Luminosity, Darker / Lighter Color) take C, M, Y
/// as an RGB colour and K as a gray of its own: Photoshop's merged CMYK within half a level
/// (`cmyk_probe`; K exact).
pub(crate) fn blend(mode: BlendMode, b: &Px, s: &Px) -> [f32; 4] {
    if mode.is_separable() {
        return std::array::from_fn(|c| crate::psblend::blend_channel(mode, b[c], s[c]));
    }
    // Darker / Lighter Color take one colour whole, by the luminance of its C, M and Y
    // complements darkened by its K complement ([`crate::psblend::pick_lum`]); equal keeps the
    // backdrop. Reference kit 72 (16384 random CMYK pairs): 0.13 % picked otherwise, all within a
    // level and a quarter of a tie; picking C, M, Y and K apart mixed half of them, and the
    // luminance of the profile's screen colour misses 8 %.
    if matches!(mode, BlendMode::DarkerColor | BlendMode::LighterColor) {
        let lum = |p: &Px| crate::psblend::pick_lum([p[0] * p[3], p[1] * p[3], p[2] * p[3]]);
        let source = if mode == BlendMode::DarkerColor { lum(s) < lum(b) } else { lum(s) > lum(b) };
        let p = if source { s } else { b };
        return [p[0], p[1], p[2], p[3]];
    }
    let cmy = crate::psblend::blend_rgb(mode, [b[0], b[1], b[2]], [s[0], s[1], s[2]]);
    let k = crate::psblend::blend_rgb(mode, [b[3]; 3], [s[3]; 3])[0];
    [cmy[0], cmy[1], cmy[2], k]
}

/// [`blend`] at layer Fill `fill`: below 100% the special eight ([`crate::psblend::fill_is_special`])
/// blend a source pulled toward the mode's neutral colour ([`crate::psblend::blend_rgb_fill`], on
/// C, M, Y's complements and on K's alone); every other mode is plain [`blend`]. Reference's
/// CMYK merges of Invert and Posterize layers at Fill 40% in each of the eight, unclipped and
/// clipped, match within 3 of 255 on screen (Fill as coverage was up to 122 off).
fn blend_fill(mode: BlendMode, b: &Px, s: &Px, fill: f32) -> [f32; 4] {
    if fill >= 1.0 || !crate::psblend::fill_is_special(mode) {
        return blend(mode, b, s);
    }
    let cmy = crate::psblend::blend_rgb_fill(mode, [b[0], b[1], b[2]], [s[0], s[1], s[2]], fill);
    let k = crate::psblend::blend_rgb_fill(mode, [b[3]; 3], [s[3]; 3], fill)[0];
    [cmy[0], cmy[1], cmy[2], k]
}

/// Straight-alpha source over straight-alpha backdrop (W3C/PDF general formula with
/// [`blend`]).
pub(crate) fn composite_px(mode: BlendMode, b: Px, s: Px, opacity: f32) -> Px {
    let (ab, as_) = (b[4], s[4] * opacity);
    if as_ <= 0.0 {
        return b;
    }
    let ao = as_ + ab * (1.0 - as_);
    if ao <= 0.0 {
        return [0.0; 5];
    }
    let bl = blend(mode, &b, &s);
    let mut out = [0.0; 5];
    for c in 0..4 {
        out[c] = ((1.0 - as_) * ab * b[c] + (1.0 - ab) * as_ * s[c] + as_ * ab * bl[c]) / ao;
    }
    out[4] = ao;
    out
}

/// Runs the RGB compositor `draw` over the backdrop's screen conversion; the pixels it changed
/// take its result back, separated through the profile.
fn island(backdrop: &mut CBuf, draw: impl FnOnce(&mut Buffer)) {
    let before: Vec<[f32; 4]> = backdrop.px.iter().map(to_rgba).collect();
    let mut rgb = Buffer { rect: backdrop.rect, px: before.clone() };
    draw(&mut rgb);
    for ((p, was), now) in backdrop.px.iter_mut().zip(&before).zip(&rgb.px) {
        if now != was {
            *p = from_rgba(*now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photosplice_color::SampleType;
    use photosplice_doc::{Document, Effect, Size};

    /// A 4 × 1 CMYK document with a bottom layer of `base` inks over all of it.
    fn doc(base: [f32; 4]) -> Document {
        doc_at(base, SampleType::F32)
    }

    /// [`doc`] at `depth`.
    fn doc_at(base: [f32; 4], depth: SampleType) -> Document {
        let mut d = Document::new("c", Size::new(4, 1), ColorMode::Cmyk, depth);
        let mut l = Layer::raster("base", d.pixel_format());
        if let Some(s) = l.surface_mut() {
            s.fill_rect(Rect::new(0, 0, 4, 1), &[base[0], base[1], base[2], base[3], 1.0]);
        }
        d.layers.push(l);
        d
    }

    /// A layer of `inks` over pixels 0..2, blended with `mode`.
    fn top(d: &Document, inks: [f32; 4], mode: BlendMode) -> Layer {
        let mut l = Layer::raster("top", d.pixel_format());
        if let Some(s) = l.surface_mut() {
            s.fill_rect(Rect::new(0, 0, 2, 1), &[inks[0], inks[1], inks[2], inks[3], 1.0]);
        }
        l.blend = mode;
        l
    }

    fn inks_at(d: &Document, x: usize) -> [f32; 4] {
        let patterns = crate::pattern::PreparedPatterns::new(&d.patterns, crate::pattern::PREPARED_PATTERN_BYTES);
        let cx = Ctx::for_doc(d, &patterns);
        inks(&composite(&d.layers, d.bounds(), &cx).px[x])
    }

    fn close(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
    }

    /// Multiply works on each ink's complement (Photoshop's merged CMYK, `cmyk_probe`): inks
    /// combine as 1 − (1 − a)(1 − b), K included.
    #[test]
    fn separable_modes_blend_each_ink() {
        let mut d = doc([0.2, 0.4, 0.0, 0.5]);
        let t = top(&d, [0.5, 0.5, 0.3, 0.2], BlendMode::Multiply);
        d.layers.push(t);
        let want = [1.0 - 0.8 * 0.5, 1.0 - 0.6 * 0.5, 1.0 - 0.7, 1.0 - 0.5 * 0.8];
        assert!(close(inks_at(&d, 0), want), "{:?}", inks_at(&d, 0));
        // Outside the top layer the base's inks are untouched.
        assert!(close(inks_at(&d, 3), [0.2, 0.4, 0.0, 0.5]));
    }

    /// Non-separable modes take C, M, Y as an RGB colour and K as a gray of its own: Hue keeps
    /// the backdrop's K, Luminosity takes the source's.
    #[test]
    fn non_separable_modes_treat_k_as_its_own_gray() {
        for (mode, k) in [(BlendMode::Hue, 0.6), (BlendMode::Luminosity, 0.1)] {
            let mut d = doc([0.1, 0.5, 0.9, 0.6]);
            let t = top(&d, [0.7, 0.2, 0.4, 0.1], mode);
            d.layers.push(t);
            let got = inks_at(&d, 0);
            let cmy = crate::psblend::blend_rgb(mode, [0.9, 0.5, 0.1], [0.3, 0.8, 0.6]);
            assert!(close(got, [1.0 - cmy[0], 1.0 - cmy[1], 1.0 - cmy[2], k]), "{mode:?}: {got:?}");
        }
    }

    /// Invert inverts each ink (Photoshop corpus `cmyk8/invert.psd`: exact).
    #[test]
    fn invert_inverts_each_ink() {
        let mut d = doc([0.2, 0.4, 0.0, 0.5]);
        d.layers.push(Layer::new("inv", LayerContent::Adjustment(Adjustment::Invert)));
        assert!(close(inks_at(&d, 2), [0.8, 0.6, 1.0, 0.5]));
    }

    /// Threshold gives paper white or pure K black, split on the inks' own lightness (Photoshop
    /// corpus cmyk8/threshold-128.psd: exact): 60 % cyan alone is light, 60 % K alone dark.
    #[test]
    fn threshold_is_white_or_k_black() {
        for (inks, black) in [([0.6, 0.0, 0.0, 0.0], false), ([0.0, 0.0, 0.0, 0.6], true), ([0.8, 0.8, 0.0, 0.0], true)] {
            let mut d = doc(inks);
            d.layers.push(Layer::new("t", LayerContent::Adjustment(Adjustment::Threshold { level: 128.0 / 255.0 })));
            let want = if black { [0.0, 0.0, 0.0, 1.0] } else { [0.0; 4] };
            assert!(close(inks_at(&d, 0), want), "{inks:?}: {:?}", inks_at(&d, 0));
        }
    }

    /// Posterize steps each ink on its own (Photoshop corpus cmyk8/posterize-4.psd: exact).
    #[test]
    fn posterize_steps_each_ink() {
        let mut d = doc([0.1, 0.4, 0.62, 0.9]);
        d.layers.push(Layer::new("p", LayerContent::Adjustment(Adjustment::Posterize { levels: 2 })));
        assert!(close(inks_at(&d, 0), [0.0, 0.0, 1.0, 1.0]), "{:?}", inks_at(&d, 0));
    }

    /// Colour adjustments change C, M, Y and leave K exactly as it was (Photoshop corpus cmyk8
    /// hue-saturation / color-balance / selective-color / photo-filter: K exact in all four).
    #[test]
    fn colour_adjustments_keep_k() {
        let mut d = doc([0.1, 0.6, 0.3, 0.45]);
        d.layers.push(Layer::new("h", LayerContent::Adjustment(Adjustment::HueSaturation { hue: 60.0, saturation: 20.0, lightness: 0.0, colorize: false, ranges: photosplice_doc::adjust::HueRange::defaults() })));
        let got = inks_at(&d, 0);
        assert!((got[3] - 0.45).abs() < 1e-6, "{got:?}");
        assert!((got[0] - 0.1).abs() > 0.05 || (got[1] - 0.6).abs() > 0.05, "hue moved the colour: {got:?}");
    }

    /// Layer effects blend per ink (two projected passes): a K-only colour overlay in Multiply
    /// at 50 % over cyan adds exactly half K, no rich-black C, M, Y.
    #[test]
    fn effects_blend_per_ink() {
        let mut d = doc([0.0; 4]);
        let mut t = top(&d, [0.5, 0.0, 0.0, 0.0], BlendMode::Normal);
        t.effects.items = vec![Effect::ColorOverlay {
            common: photosplice_doc::FxCommon::new(BlendMode::Multiply, 0.5),
            color: Color { mode: ColorMode::Cmyk, c: [0.0, 0.0, 0.0, 1.0], alpha: 1.0 },
        }];
        d.layers.push(t);
        let got = inks_at(&d, 0);
        assert!(close(got, [0.5, 0.0, 0.0, 0.5]), "{got:?}");
        // Pixels the layer and its effects don't reach keep the backdrop's inks.
        assert!(close(inks_at(&d, 3), [0.0; 4]));
    }

    /// Channel Mixer mixes ink amounts (Photoshop corpus cmyk8/channel-mixer.psd: exact): here
    /// C from 80 % C + 30 % M, K from nothing (the record is all zero).
    #[test]
    fn channel_mixer_mixes_inks() {
        let mut d = doc([0.5, 0.2, 0.0, 0.7]);
        let m = [[0.8, 0.3, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0, 0.1], [0.0; 5]];
        d.layers.push(Layer::new("m", LayerContent::Adjustment(Adjustment::ChannelMixer { matrix: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]], monochrome: false, cmyk: Some(m) })));
        assert!(close(inks_at(&d, 0), [0.46, 0.2, 0.1, 0.0]), "{:?}", inks_at(&d, 0));
    }

    fn invert_layer(blend: BlendMode, opacity: f32) -> Layer {
        let mut l = Layer::new("inv", LayerContent::Adjustment(Adjustment::Invert));
        l.blend = blend;
        l.opacity = opacity;
        l
    }

    /// Each pixel is `a` or `b` as the Dissolve noise picks at `chance` (`a` where it is below).
    fn dissolved(d: &Document, chance: f32, a: [f32; 4], b: [f32; 4]) {
        for x in 0..4 {
            let want = if crate::dissolve_noise(x as i32, 0) < chance { a } else { b };
            assert!(close(inks_at(d, x), want), "pixel {x}: {:?}, want {want:?}", inks_at(d, x));
        }
    }

    /// A Dissolve adjustment layer takes each pixel fully or not at all by the compositor's noise,
    /// its opacity the chance, as on the RGB compositor (it used to mix by opacity).
    #[test]
    fn a_dissolve_adjustment_takes_whole_pixels() {
        let base = [0.2, 0.4, 0.6, 0.1];
        let mut d = doc(base);
        d.layers.push(invert_layer(BlendMode::Dissolve, 0.5));
        dissolved(&d, 0.5, [0.8, 0.6, 0.4, 0.9], base);
    }

    /// A clipped Dissolve layer, raster or adjustment, shows each pixel fully or not at all and
    /// keeps the base's alpha, as on the RGB compositor (it used to blend like Normal).
    #[test]
    fn a_clipped_dissolve_layer_takes_whole_pixels() {
        let base = [0.2, 0.4, 0.6, 0.1];
        let mut d = doc(base);
        let mut clip = Layer::raster("clip", d.pixel_format());
        if let Some(s) = clip.surface_mut() {
            s.fill_rect(Rect::new(0, 0, 4, 1), &[0.0, 0.0, 0.0, 1.0, 1.0]);
        }
        clip.blend = BlendMode::Dissolve;
        clip.opacity = 0.5;
        clip.clipped = true;
        d.layers.push(clip);
        dissolved(&d, 0.5, [0.0, 0.0, 0.0, 1.0], base);
        let mut d = doc(base);
        let mut adj = invert_layer(BlendMode::Dissolve, 0.5);
        adj.clipped = true;
        d.layers.push(top(&d, base, BlendMode::Normal));
        if let Some(t) = d.layers.last_mut()
            && let Some(s) = t.surface_mut()
        {
            s.fill_rect(Rect::new(0, 0, 4, 1), &[base[0], base[1], base[2], base[3], 1.0]);
        }
        d.layers.push(adj);
        dissolved(&d, 0.5, [0.8, 0.6, 0.4, 0.9], base);
    }

    /// An adjustment layer at zero Fill leaves the backdrop's inks bit-exact in every blend mode
    /// (32-bit, where nothing rounds them afterwards).
    #[test]
    fn an_adjustment_at_zero_fill_keeps_the_backdrop_inks_exact() {
        let base = [0.1, 0.4, 0.7, 0.3];
        for mode in BlendMode::LAYER_MODES {
            let mut d = doc(base);
            let mut l = invert_layer(mode, 1.0);
            l.fill_opacity = 0.0;
            d.layers.push(l);
            assert_eq!(inks_at(&d, 0), inks(&from_inks(base, 1.0)), "{mode:?}");
        }
    }

    /// An Invert layer at 70% Opacity, 40% Fill in Color Dodge over inks (60, 30, 0, 0)%,
    /// unclipped and clipped: Fill pulls the source toward the mode's neutral colour and Opacity
    /// mixes the result in, as on the RGB compositor. Reference's merged CMYK stores
    /// (124, 196, 255, 255) (as 255 − ink); taking Fill as coverage gave (145, 200, 255, 255).
    #[test]
    fn adjustment_fill_changes_the_special_blend_modes_on_the_inks() {
        let base = [0.6, 0.3, 0.0, 0.0];
        let want = [124.0, 196.0, 255.0, 255.0].map(|v: f32| 1.0 - v / 255.0);
        for clipped in [false, true] {
            let mut d = doc_at(base, SampleType::U8);
            if clipped {
                let t = top(&d, base, BlendMode::Normal);
                d.layers.push(t);
            }
            let mut l = invert_layer(BlendMode::ColorDodge, 0.7);
            l.fill_opacity = 0.4;
            l.clipped = clipped;
            d.layers.push(l);
            let got = inks_at(&d, 0);
            assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() <= 1.5 / 255.0), "clipped {clipped}: {got:?} vs Reference {want:?}");
        }
    }

    /// A pixel layer at 70% Opacity, 40% Fill and half alpha in Color Dodge, unclipped and clipped
    /// onto an opaque base: Fill pulls the source toward the mode's neutral colour and Opacity ×
    /// alpha covers the backdrop, as on the RGB compositor (`psblend::composite_fill`).
    /// Reference's merged CMYK stores (247, 43, 79, 255) over (242, 38, 64, 255) for a source of
    /// (102, 179, 255, 255) (as 255 − ink); taking Fill as coverage gave (244, 51, 91, 255).
    #[test]
    fn pixel_layer_fill_changes_the_special_blend_modes_on_the_inks() {
        let stored = |v: [f32; 4]| v.map(|v| 1.0 - v / 255.0);
        let base = stored([242.0, 38.0, 64.0, 255.0]);
        let src = stored([102.0, 179.0, 255.0, 255.0]);
        let want = stored([247.0, 43.0, 79.0, 255.0]);
        for clipped in [false, true] {
            let mut d = doc_at(base, SampleType::U8);
            if clipped {
                let t = top(&d, base, BlendMode::Normal);
                d.layers.push(t);
            }
            let mut l = Layer::raster("top", d.pixel_format());
            if let Some(s) = l.surface_mut() {
                s.fill_rect(Rect::new(0, 0, 2, 1), &[src[0], src[1], src[2], src[3], 128.0 / 255.0]);
            }
            l.blend = BlendMode::ColorDodge;
            l.opacity = 0.7;
            l.fill_opacity = 0.4;
            l.clipped = clipped;
            d.layers.push(l);
            let got = inks_at(&d, 0);
            assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() <= 1.5 / 255.0), "clipped {clipped}: {got:?} vs Reference {want:?}");
        }
    }

    /// A pixel layer in one of the special eight at zero Fill leaves the backdrop's inks exact,
    /// unclipped and clipped (32-bit, where nothing rounds them afterwards).
    #[test]
    fn a_pixel_layer_at_zero_fill_keeps_the_backdrop_inks_exact() {
        let base = [0.1, 0.4, 0.7, 0.3];
        for mode in BlendMode::LAYER_MODES.into_iter().filter(|m| crate::psblend::fill_is_special(*m)) {
            for clipped in [false, true] {
                let mut d = doc(base);
                if clipped {
                    let t = top(&d, base, BlendMode::Normal);
                    d.layers.push(t);
                }
                let mut l = top(&d, [0.6, 0.2, 0.9, 0.5], mode);
                l.fill_opacity = 0.0;
                l.clipped = clipped;
                d.layers.push(l);
                assert_eq!(inks_at(&d, 0), inks(&from_inks(base, 1.0)), "{mode:?} clipped {clipped}");
            }
        }
    }

    /// Every one of the special eight, unclipped and clipped: the blend at Fill on each ink's
    /// complement ([`crate::psblend::blend_rgb_fill`], K on its own), mixed in by Opacity alone.
    #[test]
    fn special_eight_take_fill_inside_the_blend_on_the_inks() {
        let base = [0.15, 0.55, 0.8, 0.35];
        for mode in BlendMode::LAYER_MODES.into_iter().filter(|m| crate::psblend::fill_is_special(*m)) {
            for clipped in [false, true] {
                let mut d = doc(base);
                if clipped {
                    let t = top(&d, base, BlendMode::Normal);
                    d.layers.push(t);
                }
                let mut l = invert_layer(mode, 0.7);
                l.fill_opacity = 0.4;
                l.clipped = clipped;
                d.layers.push(l);
                let b = from_inks(base, 1.0);
                let s = [1.0 - b[0], 1.0 - b[1], 1.0 - b[2], 1.0 - b[3]];
                let cmy = crate::psblend::blend_rgb_fill(mode, [b[0], b[1], b[2]], [s[0], s[1], s[2]], 0.4);
                let k = crate::psblend::blend_rgb_fill(mode, [b[3]; 3], [s[3]; 3], 0.4)[0];
                let want: [f32; 4] = std::array::from_fn(|c| 1.0 - (b[c] + ([cmy[0], cmy[1], cmy[2], k][c] - b[c]) * 0.7));
                let got = inks_at(&d, 0);
                assert!(close(got, want), "{mode:?} clipped {clipped}: {got:?} vs {want:?}");
            }
        }
    }

    /// Transparency Shapes Layer off: a clipped layer in one of the special eight takes its own
    /// alpha as Fill as it does unclipped, so over an opaque base the two give the same inks,
    /// masked pixels included.
    #[test]
    fn transparency_shapes_off_moves_clipped_ink_alpha_into_fill() {
        let base = [0.7, 0.2, 0.5, 0.8];
        for mode in BlendMode::LAYER_MODES.into_iter().filter(|m| crate::psblend::fill_is_special(*m)) {
            for fill in [1.0, 0.6] {
                let render = |clipped: bool| {
                    let mut d = doc(base);
                    if clipped {
                        // An opaque clip base over the whole row.
                        let mut t = top(&d, base, BlendMode::Normal);
                        if let Some(s) = t.surface_mut() {
                            s.fill_rect(Rect::new(0, 0, 4, 1), &[base[0], base[1], base[2], base[3], 1.0]);
                        }
                        d.layers.push(t);
                    }
                    let mut l = Layer::raster("top", d.pixel_format());
                    if let Some(s) = l.surface_mut() {
                        s.fill_rect(Rect::new(0, 0, 3, 1), &[0.1, 0.4, 0.7, 0.2, 0.5]);
                    }
                    let mut mask = photosplice_doc::LayerMask::reveal_all();
                    mask.surface.fill_rect(Rect::new(1, 0, 2, 1), &[0.4]);
                    l.mask = Some(mask);
                    l.blend = mode;
                    l.clipped = clipped;
                    l.transparency_shapes = false;
                    l.opacity = 0.8;
                    l.fill_opacity = fill;
                    d.layers.push(l);
                    (0..4).map(|x| inks_at(&d, x)).collect::<Vec<_>>()
                };
                let (free, clipped) = (render(false), render(true));
                for (x, (a, b)) in free.iter().zip(&clipped).enumerate() {
                    assert!(close(*a, *b), "{mode:?} fill {fill} pixel {x}: unclipped {a:?}, clipped {b:?}");
                }
            }
        }
    }

    /// A shape's vector stroke keeps full strength, in its own inks, at a reduced layer Fill
    /// (Reference 2022, 8-bit CMYK: a C 60 M 10 backdrop, a M 90 Y 85 rectangle 10..30 with a
    /// 4 px 100 % K stroke; the stroke stays pure K, the interior fades by Fill).
    #[test]
    fn shape_stroke_keeps_full_strength_at_reduced_fill() {
        use photosplice_doc::vector::{Path, ShapeLayer, ShapeStroke, StrokeAlign, Subpath};
        for (align, stroke_x) in [(StrokeAlign::Inside, 11), (StrokeAlign::Outside, 8)] {
            for (fill, centre) in [(0.0, [0.6, 0.098, 0.0, 0.0]), (0.5, [0.298, 0.498, 0.427, 0.0])] {
                let mut d = Document::new("c", Size::new(40, 40), ColorMode::Cmyk, SampleType::U8);
                let mut bg = Layer::raster("bg", d.pixel_format());
                if let Some(s) = bg.surface_mut() {
                    s.fill_rect(Rect::new(0, 0, 40, 40), &[0.6, 0.1, 0.0, 0.0, 1.0]);
                }
                d.layers.push(bg);
                let path = Path::new(vec![Subpath::polygon(&[(10.0, 10.0), (30.0, 10.0), (30.0, 30.0), (10.0, 30.0)])]);
                let ink = |c: [f32; 4]| Color { mode: ColorMode::Cmyk, c, alpha: 1.0 };
                let mut sh = ShapeLayer {
                    path,
                    fill: Some(Fill::Solid(ink([0.0, 0.9, 0.85, 0.0]))),
                    stroke: Some(ShapeStroke { width: 4.0, align, paint: Fill::Solid(ink([0.0, 0.0, 0.0, 1.0])), ..ShapeStroke::default() }),
                    ..ShapeLayer::default()
                };
                sh.cache = Some(photosplice_vector::render_shape(&sh, d.pixel_format(), d.bounds()));
                let mut l = Layer::new("shape", LayerContent::Shape(sh));
                l.fill_opacity = fill;
                d.layers.push(l);
                let patterns = crate::pattern::PreparedPatterns::new(&d.patterns, crate::pattern::PREPARED_PATTERN_BYTES);
                let cx = Ctx::for_doc(&d, &patterns);
                let out = composite(&d.layers, d.bounds(), &cx);
                let at = |x: usize, y: usize| inks(&out.px[y * 40 + x]);
                let near = |a: [f32; 4], b: [f32; 4]| a.iter().zip(b).all(|(x, y)| (x - y).abs() <= 1.5 / 255.0);
                assert!(near(at(stroke_x, 20), [0.0, 0.0, 0.0, 1.0]), "{align:?} Fill {fill}: stroke {:?}", at(stroke_x, 20));
                assert!(near(at(20, 20), centre), "{align:?} Fill {fill}: centre {:?}, Reference {centre:?}", at(20, 20));
            }
        }
    }

    /// Blending Options › Channels: a layer that leaves K out keeps the backdrop's K.
    #[test]
    fn excluded_channels_keep_the_backdrop_ink() {
        let mut d = doc([0.2, 0.4, 0.0, 0.5]);
        let mut t = top(&d, [0.9, 0.9, 0.9, 0.1], BlendMode::Normal);
        t.excluded_channels = 1 << 3;
        d.layers.push(t);
        assert!(close(inks_at(&d, 0), [0.9, 0.9, 0.9, 0.5]));
    }

    /// A layer drawn as an RGB island (here an effect in a non-separable mode) changes only the
    /// pixels it covers; the others keep their exact inks (pure K stays pure K, not a rich-black
    /// mix).
    #[test]
    fn rgb_islands_leave_other_pixels_exact() {
        let mut d = doc([0.0, 0.0, 0.0, 0.75]);
        let mut t = top(&d, [0.0, 1.0, 1.0, 0.0], BlendMode::Normal);
        t.effects.items = vec![Effect::ColorOverlay {
            common: photosplice_doc::FxCommon::new(BlendMode::Color, 0.2),
            color: Color { mode: ColorMode::Cmyk, c: [1.0, 0.0, 0.0, 0.0], alpha: 1.0 },
        }];
        assert!(!effects_native(&t));
        d.layers.push(t);
        assert!(close(inks_at(&d, 3), [0.0, 0.0, 0.0, 0.75]));
        let over = inks_at(&d, 0);
        assert!(over[1] > 0.5 && over[2] > 0.5, "{over:?}");
    }

    fn hs(hue: f32, saturation: f32, lightness: f32, colorize: bool) -> Layer {
        Layer::new("h", LayerContent::Adjustment(Adjustment::HueSaturation { hue, saturation, lightness, colorize, ranges: photosplice_doc::adjust::HueRange::defaults() }))
    }

    fn near(a: [f32; 4], b: [f32; 4], tol: f32) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < tol)
    }

    /// Saturation on inks stops before any ink would leave 0..100 % once Lightness has applied
    /// (Reference kit inks-hs-sat50 / inks-hs-master, exact on 192 patches each).
    #[test]
    fn saturation_holds_every_ink_in_range() {
        for (inks, (h, s, l), want) in [
            ([0.78, 0.18, 0.58, 0.055], (0.0, 50.0, 0.0), [0.96, 0.0, 0.64, 0.055]),
            ([0.22, 0.20, 0.91, 0.0], (0.0, 50.0, 0.0), [0.135, 0.11, 1.0, 0.0]),
        ] {
            let mut d = doc(inks);
            d.layers.push(hs(h, s, l, false));
            assert!(near(inks_at(&d, 0), want, 0.006), "{inks:?}: {:?}", inks_at(&d, 0));
        }
    }

    /// Colorize takes the inks as a plain RGB colour and separates the result with full black
    /// replacement (Reference kit inks-hs-colorize: 30 % K alone → (27.5, 9.2, 0, 17.1) %).
    #[test]
    fn colorize_separates_with_full_black_replacement() {
        // 16-bit, as the kit (32-bit Colorize lightens differently, and there is no 32-bit CMYK).
        let mut d = doc_at([0.0, 0.0, 0.0, 0.3], SampleType::U16);
        d.layers.push(hs(200.0, 40.0, 5.0, true));
        assert!(near(inks_at(&d, 0), [0.275, 0.092, 0.0, 0.171], 0.006), "{:?}", inks_at(&d, 0));
        // Paper stays paper.
        let mut d = doc([0.0; 4]);
        d.layers.push(hs(200.0, 40.0, 5.0, true));
        assert!(near(inks_at(&d, 0), [0.0; 4], 1e-4), "{:?}", inks_at(&d, 0));
        // Past 75 % black the coloured inks shrink with the light left (Reference kit
        // inks-hs-colorize, hue −160, 40 %, +5: 100 % K → C 16.0 M 5.3 K 93.0).
        let mut d = doc_at([0.0, 0.0, 0.0, 1.0], SampleType::U16);
        d.layers.push(hs(-160.0, 40.0, 5.0, true));
        assert!(near(inks_at(&d, 0), [0.160, 0.053, 0.0, 0.930], 0.006), "{:?}", inks_at(&d, 0));
    }

    /// Photo Filter goes through the profile: without Preserve Luminosity a 70 % K grey comes back
    /// warm, separated as the profile does (SWOP rebuilds its black from C, M and Y); with it, the
    /// source's K stays and C, M, Y's complements move back to the source's luma together, so the
    /// grey (and paper) are unchanged and pure cyan's magenta and yellow rise alike (Reference kit
    /// inks-pf-warm-d50 / -nolum: 70 % K → 52 57 60 29 without, unchanged with it).
    #[test]
    fn photo_filter_goes_through_the_profile() {
        let pf = |lum: bool| Layer::new("p", LayerContent::Adjustment(Adjustment::PhotoFilter { color: [236.0 / 255.0, 138.0 / 255.0, 0.0], density: 0.5, preserve_luminosity: lum }));
        let mut d = doc_at([0.0, 0.0, 0.0, 0.7], SampleType::U16);
        d.layers.push(pf(false));
        let o = inks_at(&d, 0);
        // Warm: yellow over magenta over cyan (how much black the profile rebuilds is its own).
        assert!(o[0] > 0.02 && o[1] > o[0] && o[2] > o[1], "{o:?}");
        for base in [[0.0, 0.0, 0.0, 0.7], [0.0; 4]] {
            let mut d = doc_at(base, SampleType::U16);
            d.layers.push(pf(true));
            assert!(near(inks_at(&d, 0), base, 1e-3), "{base:?}: {:?}", inks_at(&d, 0));
        }
        let mut d = doc_at([1.0, 0.0, 0.0, 0.0], SampleType::U16);
        let mut nolum = d.clone();
        nolum.layers.push(pf(false));
        d.layers.push(pf(true));
        let (a, b) = (inks_at(&d, 0), inks_at(&nolum, 0));
        assert!((a[3] - 0.0).abs() < 1e-4 && a[0] < b[0], "{a:?} vs {b:?}");
        assert!(((b[1] - a[1]) - (b[2] - a[2])).abs() < 0.01, "C, M, Y move together: {a:?} vs {b:?}");
    }

    /// Photo Filter separates with black point compensation both ways, and the profile's Lab
    /// tables read trilinearly (Reference kit cmyk8prof-pf-*, Warming Filter (85) through our
    /// own profile; inks in levels). Without either, 100 % K came back 98 110 153 214 at 50 %
    /// without Preserve Luminosity, Reference 72 71 96 224.
    #[test]
    fn photo_filter_separates_with_black_point_compensation() {
        let warm = photosplice_color::convert::lab_to_srgb_unclamped([67.06, 32.0, 120.0]);
        let pf = |density: f32, preserve_luminosity: bool| Layer::new("p", LayerContent::Adjustment(Adjustment::PhotoFilter { color: warm, density, preserve_luminosity }));
        // (density, Preserve Luminosity, source inks, Reference's inks, tolerance in levels)
        type Row = (f32, bool, [u8; 4], [u8; 4], f32);
        #[rustfmt::skip]
        let rows: [Row; 9] = [
            (0.5, false, [0, 0, 0, 0], [10, 39, 46, 0], 3.5),
            (0.5, false, [0, 0, 0, 64], [61, 72, 79, 19], 2.5),
            (0.5, false, [0, 64, 64, 0], [15, 100, 111, 0], 1.5),
            (0.5, false, [255, 0, 128, 128], [222, 47, 168, 127], 1.5),
            (0.5, false, [0, 0, 0, 255], [72, 71, 96, 224], 10.0),
            (0.25, true, [0, 0, 64, 255], [6, 0, 47, 255], 2.5),
            (0.25, true, [64, 0, 0, 255], [52, 6, 1, 255], 1.5),
            (0.25, true, [128, 0, 128, 0], [115, 5, 131, 0], 1.5),
            (0.25, true, [255, 255, 255, 0], [255, 255, 255, 0], 0.5),
        ];
        for (density, lum, src, want, tol) in rows {
            let mut d = doc_at(src.map(|v| f32::from(v) / 255.0), SampleType::U8);
            d.layers.push(pf(density, lum));
            let got = inks_at(&d, 0).map(|v| v * 255.0);
            for k in 0..4 {
                assert!((got[k] - f32::from(want[k])).abs() <= tol, "{density} {lum} {src:?} → {got:?}, Reference {want:?}");
            }
        }
    }

    /// Selective Color moves each ink by its own percentage, K by the black one, weighted by the
    /// range the inks' plain RGB colour falls in (Reference kit inks-selc-*: exact).
    #[test]
    fn selective_color_works_on_each_ink() {
        let sc = |relative: bool, range: usize, a: [f32; 4]| {
            let mut adjustments = [[0.0f32; 4]; 9];
            adjustments[range] = a;
            Layer::new("s", LayerContent::Adjustment(Adjustment::SelectiveColor { relative, adjustments }))
        };
        // Blacks −20 % black, relative: 90 % K alone (blacks weight 0.8) → 75.6 %.
        let mut d = doc([0.0, 0.0, 0.0, 0.9]);
        d.layers.push(sc(true, 8, [0.0, 0.0, 0.0, -20.0]));
        assert!(near(inks_at(&d, 0), [0.0, 0.0, 0.0, 0.756], 0.002), "{:?}", inks_at(&d, 0));
        // Neutrals +20 % cyan / +5 % black, relative: 50 % C + 50 % K → 57.5 % C, 51.9 % K.
        let mut d = doc([0.5, 0.0, 0.0, 0.5]);
        d.layers.push(sc(true, 7, [20.0, 0.0, 0.0, 5.0]));
        assert!(near(inks_at(&d, 0), [0.575, 0.0, 0.0, 0.519], 0.002), "{:?}", inks_at(&d, 0));
        // Reds −30 % cyan, absolute: a cut stops at no ink (20 % C at reds weight 0.54 → 9.2 %).
        let mut d = doc([0.2, 0.8, 0.9, 0.1]);
        d.layers.push(sc(false, 0, [-30.0, 0.0, 0.0, 0.0]));
        assert!((inks_at(&d, 0)[0] - 0.092).abs() < 0.002, "{:?}", inks_at(&d, 0));
    }

    /// A pass-through group below 100 % fill mixes each child's blend towards it laid Normal by
    /// the group's isolated alpha, then comes in by fill, as on the RGB compositor (Reference kit
    /// 71: 42 CMYK groups in seven modes at fills of 25, 47 and 75 % within 4 of 255 on screen,
    /// where rendering them isolated was up to 240 off).
    #[test]
    fn pass_through_groups_below_full_fill_mix_blend_and_normal() {
        let (base, top, alpha, fill) = ([0.1, 0.9, 0.8, 0.0], [0.9, 0.2, 0.0, 0.0], 0.5f32, 0.5f32);
        let mut d = doc(base);
        let mut t = Layer::raster("top", d.pixel_format());
        if let Some(s) = t.surface_mut() {
            s.fill_rect(Rect::new(0, 0, 4, 1), &[top[0], top[1], top[2], top[3], alpha]);
        }
        t.blend = BlendMode::Multiply;
        let mut g = Layer::group("g", vec![t]);
        (g.blend, g.fill_opacity) = (BlendMode::PassThrough, fill);
        d.layers.push(g);
        // By hand, in the compositor's complements: P the child's blend, N the child laid Normal,
        // mixed by (1 − a) / (2 − a) (all opaque here), then the group's fill.
        let px = |i: [f32; 4], a: f32| [1.0 - i[0], 1.0 - i[1], 1.0 - i[2], 1.0 - i[3], a];
        let (b, s) = (px(base, 1.0), px(top, alpha));
        let (p, n) = (composite_px(BlendMode::Multiply, b, s, 1.0), composite_px(BlendMode::Normal, b, s, 1.0));
        let w = crate::passthrough_fill_share(alpha);
        let want: [f32; 4] = std::array::from_fn(|c| {
            let m = p[c] * (1.0 - w) + n[c] * w;
            1.0 - (b[c] * (1.0 - fill) + m * fill)
        });
        assert!(close(inks_at(&d, 0), want), "{:?} vs {want:?}", inks_at(&d, 0));
        // Isolated (the old rendering) is something else.
        let iso = {
            let g = composite_px(BlendMode::Multiply, px([0.0; 4], 0.0), s, 1.0);
            composite_px(BlendMode::Normal, b, g, fill)
        };
        assert!(!close(inks_at(&d, 0), inks(&iso)));
    }

    /// Darker / Lighter Color take one colour whole, by the luminance of its C, M, Y
    /// complements darkened by K's (Reference kit 72): picking K apart from C, M and Y mixed
    /// the two colours.
    #[test]
    fn colour_picks_take_one_cmyk_colour_whole() {
        let cases: [([u8; 4], [u8; 4], bool, bool); 3] = [
            // (bottom, top, Darker Color takes the top, Lighter Color takes the top)
            ([60, 175, 62, 214], [43, 196, 63, 147], false, true),
            ([200, 25, 111, 145], [219, 52, 171, 19], false, true),
            ([71, 157, 146, 129], [11, 27, 250, 229], true, false),
        ];
        let f = |c: [u8; 4]| c.map(|v| f32::from(v) / 255.0);
        for (bottom, top, darker_top, lighter_top) in cases {
            for (mode, takes_top) in [(BlendMode::DarkerColor, darker_top), (BlendMode::LighterColor, lighter_top)] {
                let mut d = doc_at(f(bottom), SampleType::U8);
                let mut t = Layer::raster("top", d.pixel_format());
                if let Some(s) = t.surface_mut() {
                    let i = f(top);
                    s.fill_rect(Rect::new(0, 0, 4, 1), &[i[0], i[1], i[2], i[3], 1.0]);
                }
                t.blend = mode;
                d.layers.push(t);
                let want = if takes_top { f(top) } else { f(bottom) };
                let got = inks_at(&d, 0);
                assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.003), "{mode:?} {bottom:?} {top:?}: {got:?}");
            }
        }
    }
}
