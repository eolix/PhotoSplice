//! Advanced Blending with layer effects, against Reference resaves of synthetic files: drop
//! shadow and outer glow knockout, outside and inside strokes on see-through pixels, Blend
//! Interior Effects as Group, and Blend Clipped Layers as Group off.

use super::*;
use photosplice_color::{Color, ColorMode, PixelFormat, SampleType};
use photosplice_doc::{Document, Effect, FxCommon, FxPaint, Layer, StrokeFx, StrokePosition};
use photosplice_geom::Size;

fn levels(p: [f32; 4]) -> [i32; 3] {
    [0, 1, 2].map(|c| (p[c] * 255.0).round() as i32)
}

fn near(got: [i32; 3], want: [i32; 3], what: &str) {
    assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() <= 1), "{what}: {got:?} vs Reference {want:?}");
}

/// A 24 × 24 document over `bg` with a flat layer of `color` at `alpha` in its middle 16 × 16.
fn flat(bg: [f32; 3], color: [f32; 3], alpha: f32, fx: Vec<Effect>) -> Document {
    let mut d = Document::with_background("a", Size::new(24, 24), ColorMode::Rgb, SampleType::U8, Color::rgb(bg[0], bg[1], bg[2]));
    let mut l = Layer::raster("flat", PixelFormat::RGBA8);
    l.surface_mut().unwrap().fill_rect(Rect::new(4, 4, 20, 20), &[color[0], color[1], color[2], alpha]);
    l.effects.items = fx;
    d.layers.push(l);
    d
}

fn centre(d: &Document) -> [i32; 3] {
    levels(render(d, Rect::from_xywh(12, 12, 1, 1)).px[0])
}

/// A black Normal 100 % drop shadow the size of the shape.
fn shadow_under(knocks_out: bool) -> Effect {
    let Effect::DropShadow(mut s) = Effect::default_drop_shadow() else { panic!("a drop shadow") };
    s.common = FxCommon::new(BlendMode::Normal, 1.0);
    s.distance = 0.0;
    s.size = 0.0;
    s.knocks_out = knocks_out;
    Effect::DropShadow(s)
}

fn stroke(position: StrokePosition, color: [f32; 3]) -> Effect {
    Effect::Stroke(StrokeFx {
        common: FxCommon::new(BlendMode::Normal, 1.0),
        size: 3.0,
        position,
        paint: FxPaint::Color(Color::rgb(color[0], color[1], color[2])),
    })
}

/// Layer Knocks Out Drop Shadow: the layer composites over the bare backdrop and the shadow shows
/// by 1 − alpha, at any Fill and in any mode. Reference kit 32, mid grey over white: Normal 50 %
/// Fill at alpha 1, 0.5 and 0.25 is 191, 159, 191 (the old fill-scaled knockout gave 128 for the
/// opaque cell); Multiply and Screen at 100 % Fill, alpha 0.5, are 128 and 191.
#[test]
fn knocked_out_shadow_shows_by_one_minus_alpha() {
    let grey = [0.5; 3];
    for (alpha, fill, mode, want) in [
        (1.0, 0.5, BlendMode::Normal, 191),
        (0.5, 0.5, BlendMode::Normal, 159),
        (0.25, 0.5, BlendMode::Normal, 191),
        (0.5, 1.0, BlendMode::Normal, 128),
        (0.5, 0.0, BlendMode::Normal, 191),
        (0.5, 1.0, BlendMode::Multiply, 128),
        (0.5, 1.0, BlendMode::Screen, 191),
    ] {
        let mut d = flat([1.0; 3], grey, alpha, vec![shadow_under(true)]);
        d.layers[1].fill_opacity = fill;
        d.layers[1].blend = mode;
        near(centre(&d), [want; 3], &format!("alpha {alpha} fill {fill} {mode:?}"));
    }
    // Not knocked out: the shadow beneath the layer whole (Reference: 64).
    let mut d = flat([1.0; 3], grey, 1.0, vec![shadow_under(false)]);
    d.layers[1].fill_opacity = 0.5;
    near(centre(&d), [64; 3], "no knockout");
}

/// An outer glow is out from under the shape the same way: an opaque layer at 40 % Fill shows
/// the bare backdrop through it, no glow (Reference kit 31; it was kept at 40 %).
#[test]
fn outer_glow_stays_out_from_under_a_see_through_fill() {
    let glow = Effect::OuterGlow(photosplice_doc::Glow {
        common: FxCommon::new(BlendMode::Normal, 1.0),
        paint: FxPaint::Color(Color::rgb(1.0, 1.0, 0.0)),
        technique: photosplice_doc::GlowTechnique::Softer,
        spread: 0.5,
        size: 10.0,
        contour: photosplice_doc::Contour::Linear,
        anti_alias: false,
        range: 0.5,
        jitter: 0.0,
        noise: 0.0,
        source: photosplice_doc::GlowSource::Edge,
    });
    let mut with = flat([0.2, 0.4, 0.7], [0.9, 0.6, 0.3], 1.0, vec![glow.clone()]);
    with.layers[1].fill_opacity = 0.4;
    let mut without = with.clone();
    without.layers[1].effects.items.clear();
    assert_eq!(centre(&with), centre(&without));
    // With an outside stroke, none of it shows beneath a see-through layer either: the pixel is
    // the stroke's alone (Reference kit 35).
    let out = stroke(StrokePosition::Outside, [0.1, 0.1, 0.4]);
    let mut with = flat([0.2, 0.4, 0.7], [0.9, 0.6, 0.3], 0.75, vec![glow, out.clone()]);
    with.layers[1].fill_opacity = 0.5;
    let mut stroke_only = with.clone();
    stroke_only.layers[1].effects.items = vec![out];
    assert_eq!(centre(&with), centre(&stroke_only));
}

/// An Inside Stroke takes every pixel short of opaque as its edge: a flat 75 %-alpha region is
/// stroked whole (Reference kit 36 on a 50 %-Fill Screen layer: (32, 45, 121), backdrop × ¼ +
/// stroke × ¾; seeded only where the alpha dips, it lay deep inside and stayed (120, 137, 188)).
#[test]
fn inside_stroke_covers_see_through_pixels() {
    let mut d = flat([0.2, 0.4, 0.7], [0.9, 0.6, 0.3], 0.75, vec![stroke(StrokePosition::Inside, [0.1, 0.1, 0.4])]);
    d.layers[1].fill_opacity = 0.5;
    d.layers[1].blend = BlendMode::Screen;
    near(centre(&d), [32, 45, 121], "inside stroke");
}

/// Blend Interior Effects as Group leaves Inner Shadow, the strokes and Bevel & Emboss as they
/// are (Reference kit 36: identical resaves with it on and off, Screen and Multiply at 50 % Fill)
/// and takes in only the overlays, satin and inner glows.
#[test]
fn interior_group_takes_in_only_overlays_satin_and_inner_glows() {
    let Effect::DropShadow(ish) = Effect::default_drop_shadow() else { panic!("a drop shadow") };
    let inner_shadow = Effect::InnerShadow(photosplice_doc::Shadow { knocks_out: false, size: 6.0, ..ish });
    for fx in [inner_shadow, stroke(StrokePosition::Inside, [0.1, 0.1, 0.4]), stroke(StrokePosition::Outside, [0.1, 0.1, 0.4])] {
        for (mode, fill) in [(BlendMode::Screen, 0.5), (BlendMode::Multiply, 1.0)] {
            let mut off = flat([0.2, 0.4, 0.7], [0.9, 0.6, 0.3], 1.0, vec![fx.clone()]);
            off.layers[1].fill_opacity = fill;
            off.layers[1].blend = mode;
            let mut on = off.clone();
            on.layers[1].blend_interior = true;
            let (a, b) = (render(&off, off.bounds()).px, render(&on, on.bounds()).px);
            let worst = a.iter().zip(&b).flat_map(|(p, q)| (0..4).map(move |c| (p[c] - q[c]).abs())).fold(0.0f32, f32::max);
            assert!(worst <= 1.0 / 255.0, "{} {mode:?} fill {fill}: {worst}", fx.label());
        }
    }
    // An overlay does join the group: on a Multiply layer it multiplies the backdrop with it.
    let overlay = Effect::ColorOverlay { common: FxCommon::new(BlendMode::Normal, 1.0), color: Color::rgb(0.2, 0.7, 0.3) };
    let mut off = flat([0.2, 0.4, 0.7], [0.9, 0.6, 0.3], 1.0, vec![overlay]);
    off.layers[1].blend = BlendMode::Multiply;
    let mut on = off.clone();
    on.layers[1].blend_interior = true;
    assert_ne!(centre(&off), centre(&on));
}

/// Blend Clipped Layers as Group off: the base blends at full strength inside its shape, the
/// clipped layer over it in its own mode, and the result comes in by the base's alpha. Reference
/// kit 31 clip-nogroup: an Overlay green clipped to a 50 %-alpha Multiply orange over
/// (155, 141, 117) is (94, 114, 62); fading each by the alpha gave (99, 133, 47).
#[test]
fn ungrouped_clipped_layers_come_in_by_the_base_alpha() {
    let bg = [155.0 / 255.0, 141.0 / 255.0, 117.0 / 255.0];
    let mut d = flat(bg, [0.85, 0.35, 0.15], 0.5, Vec::new());
    d.layers[1].blend = BlendMode::Multiply;
    d.layers[1].blend_clipped = false;
    let mut c = Layer::raster("clip", PixelFormat::RGBA8);
    c.surface_mut().unwrap().fill_rect(Rect::new(0, 0, 24, 24), &[0.1, 0.9, 0.2, 1.0]);
    c.clipped = true;
    c.blend = BlendMode::Overlay;
    d.layers.push(c);
    near(centre(&d), [94, 114, 62], "clipped, ungrouped");
}
