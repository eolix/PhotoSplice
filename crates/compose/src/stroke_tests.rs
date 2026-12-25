//! Stroke effects on shape layers: the outline, the vector stroke's place, gradient frames.

use super::*;
use photosplice_color::{Color, ColorMode, PixelFormat, SampleType};
use photosplice_doc::vector::{Path, ShapeLayer, ShapeStroke, StrokeAlign, Subpath};
use photosplice_doc::{Effect, FxCommon, FxPaint, Gradient, GradientStyle, Layer, LayerContent, LayerMask, StrokeFx, StrokePosition};
use photosplice_geom::Size;

const E: f32 = 2.0 / 255.0;

fn close4(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= E)
}

fn doc(w: u32, h: u32) -> Document {
    Document::with_background("t", Size::new(w, h), ColorMode::Rgb, SampleType::U8, Color::WHITE)
}

fn px(doc: &Document, x: i32, y: i32) -> [f32; 4] {
    render(doc, Rect::from_xywh(x, y, 1, 1)).px[0]
}

fn stroke(size: f32, position: StrokePosition, paint: FxPaint) -> Effect {
    Effect::Stroke(StrokeFx { common: FxCommon::new(BlendMode::Normal, 1.0), size, position, paint })
}

fn blue() -> FxPaint {
    FxPaint::Color(Color::rgb(0.0, 0.0, 1.0))
}

/// A shape layer over the square `x0..x1` with its Photoshop-style cached pixels.
fn shape(x0: f64, x1: f64, fill: Fill, stroke: Option<ShapeStroke>) -> Layer {
    let path = Path::new(vec![Subpath::polygon(&[(x0, x0), (x1, x0), (x1, x1), (x0, x1)])]);
    let mut sh = ShapeLayer { path, fill: Some(fill), stroke, live: None, align_edges: false, cache: None, psd_raw: None, density: 1.0, feather: 0.0 };
    sh.cache = Some(photosplice_vector::render_shape(&sh, PixelFormat::RGBA8, Rect::new(0, 0, 40, 40)));
    Layer::new("shape", LayerContent::Shape(sh))
}

fn gradient_shape(width: u32, height: u32) -> ShapeLayer {
    let (w, h) = (f64::from(width), f64::from(height));
    ShapeLayer {
        path: Path::new(vec![Subpath::polygon(&[(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)])]),
        fill: Some(Fill::gradient(vec![(0.0, Color::BLACK), (1.0, Color::WHITE)], 0.0, 1.0, GradientStyle::Linear, false)),
        stroke: Some(ShapeStroke { width: 4.0, ..ShapeStroke::default() }),
        live: None,
        align_edges: false,
        cache: None,
        psd_raw: None,
        density: 1.0,
        feather: 0.0,
    }
}

#[test]
fn split_stroked_gradient_with_effect_keeps_document_precision() {
    for depth in [SampleType::U8, SampleType::U16, SampleType::F32] {
        let mut d = Document::with_background("t", Size::new(4000, 40), ColorMode::Rgb, depth, Color::WHITE);
        let mut sh = gradient_shape(4000, 40);
        sh.cache = Some(photosplice_vector::render_shape(&sh, d.pixel_format(), d.bounds()));
        let mut layer = Layer::new("gradient shape", LayerContent::Shape(sh));
        layer.effects.items = vec![stroke(1.0, StrokePosition::Outside, blue())];
        d.layers.push(layer);
        let row = render(&d, Rect::from_xywh(0, 20, 4000, 1));
        let mut levels: Vec<u32> = row.px.iter().map(|p| (p[0] * 65535.0).round() as u32).collect();
        levels.sort_unstable();
        levels.dedup();
        if depth == SampleType::U8 {
            assert!(levels.len() <= 256, "8-bit control: {} levels", levels.len());
        } else {
            assert!(levels.len() > 3000, "{depth:?}: split gradient has only {} levels", levels.len());
        }
    }
}

#[test]
fn split_cache_keeps_same_shape_separate_at_each_document_depth() {
    let canvas = Rect::new(0, 0, 64, 8);
    let mut sh = gradient_shape(64, 8);
    // Keep the shape and cached tile identities identical while only the document depth changes.
    sh.cache = Some(photosplice_vector::render_shape(&sh, PixelFormat::RGBA32F, canvas));
    let mut layer = Layer::new("same shape", LayerContent::Shape(sh.clone()));
    layer.effects.items = vec![stroke(1.0, StrokePosition::Outside, blue())];
    for depth in [SampleType::U8, SampleType::U16, SampleType::F32, SampleType::U8] {
        let mut d = Document::with_background("t", Size::new(64, 8), ColorMode::Rgb, depth, Color::WHITE);
        d.layers.push(layer.clone());
        let expected = photosplice_vector::render_shape(&sh, PixelFormat::RGBA8.with_sample(depth), canvas).pixel(17, 4)[0];
        // An integer document stores the composite at its depth (`quantize_opaque`).
        let expected = crate::adjustment_quantum(depth).map_or(expected, |q| (expected * q + 0.5).floor() / q);
        let actual = px(&d, 17, 4)[0];
        assert!((actual - expected).abs() < 1e-6, "{depth:?}: got {actual}, expected {expected}; split cache must include document depth");
    }
}

#[test]
fn outline_share_treats_stroke_and_shape_as_disjoint_areas() {
    // Outside the shape the stroke covers the pixel; inside it nothing.
    assert_eq!(effects::outline_share(0.0, 0.0), 1.0);
    assert_eq!(effects::outline_share(1.0, 0.3), 0.0);
    assert_eq!(effects::outline_share(1.0, 1.0), 0.0);
    // Beneath an opaque edge pixel the result ends opaque: share + l (1 - share) = 1 - cov + l.
    let (cov, l) = (0.6, 0.6);
    let s = effects::outline_share(cov, l);
    assert!((s + l * (1.0 - s) - (1.0 - cov + l).min(1.0)).abs() < 1e-6);
    // A faded fill keeps the edge part of the stroke only.
    let s = effects::outline_share(0.6, 0.0);
    assert!((s - 0.4).abs() < 1e-6);
    assert_eq!(effects::outline_share(0.5, 1.0), 1.0);
    assert!(effects::outline_share(f32::NAN, 0.5).is_finite() || effects::outline_share(f32::NAN, 0.5).is_nan());
}

#[test]
fn filled_shape_stroke_follows_the_outline_where_the_fill_fades_out() {
    let mut d = doc(40, 40);
    let mut transparent = Color::rgb(1.0, 0.0, 0.0);
    transparent.alpha = 0.0;
    let fade = Fill::gradient(vec![(0.0, Color::rgb(1.0, 0.0, 0.0)), (1.0, transparent)], 0.0, 1.0, GradientStyle::Linear, false);
    let mut l = shape(10.0, 30.0, fade, None);
    l.effects.items = vec![stroke(3.0, StrokePosition::Outside, blue()), stroke(2.0, StrokePosition::Inside, FxPaint::Color(Color::rgb(0.0, 1.0, 0.0)))];
    d.layers.push(l);
    // The opaque side and the faded side both carry the outside stroke along the path.
    assert!(close4(px(&d, 8, 20), [0.0, 0.0, 1.0, 1.0]), "{:?}", px(&d, 8, 20));
    assert!(close4(px(&d, 31, 20), [0.0, 0.0, 1.0, 1.0]), "{:?}", px(&d, 31, 20));
    // ... and the inside stroke, even where the fill is transparent.
    assert!(close4(px(&d, 28, 20), [0.0, 1.0, 0.0, 1.0]), "{:?}", px(&d, 28, 20));
    // Between them the faded fill shows the background.
    assert!(px(&d, 25, 20)[0] > 0.9 && px(&d, 25, 20)[1] > 0.5, "{:?}", px(&d, 25, 20));
}

#[test]
fn outside_stroke_fills_the_rest_of_a_shapes_edge_pixel() {
    // The right edge at x = 30.5 covers half of column 30: an opaque fill and the stroke beneath
    // it end opaque there (no seam of backdrop between them).
    let mut d = Document::new("t", Size::new(40, 40), ColorMode::Rgb, SampleType::U8);
    let mut l = shape(10.0, 30.5, Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), None);
    l.effects.items = vec![stroke(3.0, StrokePosition::Outside, blue())];
    d.layers.clear();
    d.layers.push(l);
    let p = px(&d, 30, 20);
    assert!((p[3] - 1.0).abs() <= E, "{p:?}");
    // Half each, give or take the sample column on the edge (Reference's 17 × 15 grid).
    assert!((p[0] - 0.5).abs() <= 1.0 / 17.0 && (p[2] - 0.5).abs() <= 1.0 / 17.0, "{p:?}");
}

#[test]
fn vector_stroke_stays_above_interior_effects_and_below_the_stroke_effect() {
    let mut d = doc(40, 40);
    let vs = ShapeStroke { width: 4.0, align: StrokeAlign::Inside, paint: Fill::Solid(Color::rgb(0.0, 1.0, 0.0)), ..ShapeStroke::default() };
    let mut l = shape(10.0, 30.0, Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), Some(vs));
    l.effects.items = vec![
        Effect::ColorOverlay { common: FxCommon::new(BlendMode::Normal, 1.0), color: Color::rgb(0.0, 0.0, 1.0) },
        stroke(1.0, StrokePosition::Inside, FxPaint::Color(Color::rgb(1.0, 1.0, 0.0))),
    ];
    d.layers.push(l);
    assert!(close4(px(&d, 10, 20), [1.0, 1.0, 0.0, 1.0]), "stroke effect on top: {:?}", px(&d, 10, 20));
    assert!(close4(px(&d, 12, 20), [0.0, 1.0, 0.0, 1.0]), "vector stroke over the overlay: {:?}", px(&d, 12, 20));
    assert!(close4(px(&d, 20, 20), [0.0, 0.0, 1.0, 1.0]), "overlay on the fill: {:?}", px(&d, 20, 20));
}

#[test]
fn a_stroked_shapes_mask_applies_to_fill_and_stroke_together() {
    let mut d = Document::new("t", Size::new(40, 40), ColorMode::Rgb, SampleType::U8);
    d.layers.clear();
    let vs = ShapeStroke { width: 4.0, align: StrokeAlign::Inside, paint: Fill::Solid(Color::rgb(0.0, 1.0, 0.0)), ..ShapeStroke::default() };
    let mut l = shape(10.0, 30.0, Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), Some(vs));
    let mut m = LayerMask::reveal_all();
    m.surface = photosplice_raster::Surface::with_default(PixelFormat::GRAY8, &[0.5]);
    l.mask = Some(m);
    let mut clip = Layer::raster("clip", PixelFormat::RGBA8);
    clip.surface_mut().unwrap().fill_rect(Rect::new(0, 0, 40, 40), &[0.0, 0.0, 1.0, 1.0]);
    clip.clipped = true;
    d.layers.push(l.clone());
    d.layers.push(clip.clone());
    // On the vector stroke: the stroke's colour at the mask's 50 %, not 75 %.
    let p = px(&d, 12, 20);
    assert!(close4(p, [0.0, 1.0, 0.0, 0.5]), "{p:?}");
    // With effects too.
    l.effects.items = vec![Effect::ColorOverlay { common: FxCommon::new(BlendMode::Normal, 1.0), color: Color::rgb(1.0, 1.0, 1.0) }];
    d.layers = vec![l.clone()];
    let p = px(&d, 12, 20);
    assert!(close4(p, [0.0, 1.0, 0.0, 0.5]), "without clipped layers: {p:?}");
    d.layers = vec![l, clip];
    let p = px(&d, 12, 20);
    assert!(close4(p, [0.0, 1.0, 0.0, 0.5]), "{p:?}");
}

#[test]
fn gradient_stroke_spans_the_strokes_extent() {
    let mut d = doc(40, 40);
    let mut l = Layer::raster("sq", PixelFormat::RGBA8);
    l.surface_mut().unwrap().fill_rect(Rect::new(10, 10, 30, 30), &[1.0, 0.0, 0.0, 1.0]);
    let g = Gradient { stops: vec![(0.0, Color::BLACK), (1.0, Color::WHITE)], angle: 90.0, ..Gradient::default() };
    l.effects.items = vec![stroke(4.0, StrokePosition::Outside, FxPaint::Gradient(g))];
    d.layers.push(l);
    // The frame is the square grown by the stroke's 4 px (6..34), laid out like every linear gradient
    // (fill_layout::gradient_layout); the layer's own bounds would give other values.
    let t_in = |frame: Rect, x: i32, y: i32| {
        let (a, s, o) = crate::fill_layout::gradient_layout(GradientStyle::Linear, 90.0, 1.0, (0.0, 0.0), frame);
        effects::gradient_t(GradientStyle::Linear, a, s, false, o, frame, x as f32 + 0.5, y as f32 + 0.5)
    };
    let (stroke_frame, layer_frame) = (Rect::new(6, 6, 34, 34), Rect::new(10, 10, 30, 30));
    for y in [6, 9, 31, 33] {
        let p = px(&d, 20, y);
        assert!((p[0] - t_in(stroke_frame, 20, y)).abs() <= 0.01, "row {y}: {p:?}");
    }
    assert!((t_in(stroke_frame, 20, 9) - t_in(layer_frame, 20, 9)).abs() > 0.05);
}

#[test]
fn several_strokes_stack_top_instance_first() {
    // Multiple instances: the first listed is on top; an outer wider stroke shows past it.
    let mut d = doc(60, 60);
    let mut l = Layer::raster("sq", PixelFormat::RGBA8);
    l.surface_mut().unwrap().fill_rect(Rect::new(20, 20, 40, 40), &[1.0, 0.0, 0.0, 1.0]);
    l.effects.items = vec![
        stroke(2.0, StrokePosition::Outside, FxPaint::Color(Color::rgb(0.0, 1.0, 0.0))),
        stroke(5.0, StrokePosition::Outside, blue()),
        stroke(2.0, StrokePosition::Inside, FxPaint::Color(Color::rgb(1.0, 1.0, 0.0))),
    ];
    d.layers.push(l);
    assert!(close4(px(&d, 19, 30), [0.0, 1.0, 0.0, 1.0]));
    assert!(close4(px(&d, 16, 30), [0.0, 0.0, 1.0, 1.0]));
    assert!(close4(px(&d, 20, 30), [1.0, 1.0, 0.0, 1.0]));
    assert!(close4(px(&d, 14, 30), [1.0; 4]));
}

#[test]
fn hairline_vector_stroke_keeps_the_files_edge_pixel_colour() {
    // The file's shape was snapped to whole pixels (Align Edges) with a 0.25 px stroke: its edge
    // pixels are opaque and mostly fill. Our path sits off the pixel grid, so our fill covers only
    // part of an edge pixel; fitting the stroke to the file's pixels must keep their colour there,
    // not paint the edge in the stroke's full colour. At every depth.
    for (sample, fmt, edge, fill) in [
        (SampleType::U8, PixelFormat::RGBA8, 0.86, 1.0),
        (SampleType::U16, PixelFormat::RGBA16, 0.86, 1.0),
        (SampleType::F32, PixelFormat::RGBA32F, 0.86, 1.0),
        (SampleType::F32, PixelFormat::RGBA32F, 2.0, 2.0),
    ] {
        let mut d = Document::with_background("t", Size::new(40, 40), ColorMode::Rgb, sample, Color::WHITE);
        let vs = ShapeStroke { width: 0.25, paint: Fill::Solid(Color::rgb(0.48, 0.48, 0.48)), ..ShapeStroke::default() };
        let path = Path::new(vec![Subpath::polygon(&[(10.3, 10.3), (29.7, 10.3), (29.7, 29.7), (10.3, 29.7)])]);
        let mut cache = photosplice_raster::Surface::new(fmt);
        cache.fill_rect(Rect::new(10, 10, 30, 30), &[edge, edge, edge, 1.0]);
        cache.fill_rect(Rect::new(11, 11, 29, 29), &[fill, fill, fill, 1.0]);
        let sh = ShapeLayer {
            path,
            fill: Some(Fill::Solid(Color::rgb(fill, fill, fill))),
            stroke: Some(vs),
            live: None,
            align_edges: false,
            cache: Some(cache),
            psd_raw: None,
            density: 1.0,
            feather: 0.0,
        };
        let mut l = Layer::new("shape", LayerContent::Shape(sh));
        // Any layer effect sends the shape through the fill/stroke split.
        l.effects.items = vec![Effect::default_drop_shadow()];
        d.layers.push(l);
        for (x, y) in [(10, 20), (29, 20), (20, 10), (20, 29)] {
            let p = px(&d, x, y);
            assert!(close4(p, [edge, edge, edge, 1.0]), "{sample:?} edge pixel ({x}, {y}): {p:?}");
        }
        // The interior keeps the fill.
        assert!(close4(px(&d, 20, 20), [fill, fill, fill, 1.0]), "{sample:?} {:?}", px(&d, 20, 20));
    }
}

#[test]
fn outside_stroke_on_raster_layer_does_not_paint_inside_opaque_pixels() {
    let mut d = doc(40, 40);
    let mut pixels = photosplice_raster::Surface::new(PixelFormat::RGBA8);
    pixels.fill_rect(Rect::new(15, 15, 25, 25), &[1.0, 0.0, 0.0, 1.0]);
    let mut l = Layer::new("raster", LayerContent::Raster(pixels));
    l.effects.items = vec![stroke(3.0, StrokePosition::Outside, blue())];
    d.layers.push(l);
    let center = px(&d, 20, 20);
    assert!(close4(center, [1.0, 0.0, 0.0, 1.0]), "interior must stay red, got: {center:?}");
    let stroke_pixel = px(&d, 13, 20);
    assert!(close4(stroke_pixel, [0.0, 0.0, 1.0, 1.0]), "outside stroke must be blue, got: {stroke_pixel:?}");
}

/// Beneath an opaque pixel the Outside stroke has no share, so a Multiply layer blended as a
/// group with its interior effects (where the layer's mode meets what lies beneath it inside the
/// style) multiplies the backdrop there, not the stroke colour (red × blue would be black), for a
/// raster layer and a filled shape alike.
#[test]
fn outside_stroke_under_multiply_layer_leaves_interior_to_backdrop() {
    let mut pixels = photosplice_raster::Surface::new(PixelFormat::RGBA8);
    pixels.fill_rect(Rect::new(15, 15, 25, 25), &[1.0, 0.0, 0.0, 1.0]);
    let layers = [("raster", Layer::new("raster", LayerContent::Raster(pixels))), ("shape", shape(15.0, 25.0, Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), None))];
    for (what, mut l) in layers {
        let mut d = doc(40, 40);
        l.blend = BlendMode::Multiply;
        l.blend_interior = true;
        l.effects.items = vec![stroke(3.0, StrokePosition::Outside, blue())];
        d.layers.push(l);
        let center = px(&d, 20, 20);
        assert!(close4(center, [1.0, 0.0, 0.0, 1.0]), "{what}: interior must be red × white, got: {center:?}");
        let stroke_pixel = px(&d, 13, 20);
        assert!(close4(stroke_pixel, [0.0, 0.0, 1.0, 1.0]), "{what}: outside stroke must be blue, got: {stroke_pixel:?}");
    }
}

#[test]
fn outside_stroke_on_partial_fill_raster_layer_keeps_interior_free_of_stroke() {
    let mut d = Document::new("t", Size::new(40, 40), ColorMode::Rgb, SampleType::U8);
    let mut pixels = photosplice_raster::Surface::new(PixelFormat::RGBA8);
    pixels.fill_rect(Rect::new(15, 15, 25, 25), &[1.0, 0.0, 0.0, 1.0]);
    let mut l = Layer::new("raster", LayerContent::Raster(pixels));
    l.fill_opacity = 0.5;
    l.effects.items = vec![stroke(3.0, StrokePosition::Outside, blue())];
    d.layers.push(l);
    let center = px(&d, 20, 20);
    assert!(close4(center, [1.0, 0.0, 0.0, 0.5]), "interior must be 50% red: {center:?}");
    let stroke_pixel = px(&d, 13, 20);
    assert!(close4(stroke_pixel, [0.0, 0.0, 1.0, 1.0]), "outside stroke must be blue: {stroke_pixel:?}");
}

/// A gradient stroke's frame grows past the layer by the stroke's outside width (rounded up), at
/// least a pixel, whatever the gradient's style, and a stroke not aligned with the layer grows the
/// canvas alike (Reference kits radial-strokes and stroke-frames: a 40 × 19 rectangle's 12 px
/// Outside stroke spans 64 px, its 9 px Inside stroke 42, a Center 3 one 44; on a 160 × 120
/// canvas 184 and 162).
#[test]
fn gradient_stroke_frames_grow_by_the_outside_width() {
    let mut d = Document::with_background("s", Size::new(160, 120), ColorMode::Rgb, SampleType::U8, Color::WHITE);
    let mut l = Layer::raster("rect", PixelFormat::RGBA8);
    l.surface_mut().unwrap().fill_rect(Rect::new(60, 50, 100, 69), &[0.5, 0.5, 0.5, 1.0]);
    for (st, want) in [
        (gradient_stroke(GradientStyle::Radial, true, StrokePosition::Outside, 12.0), Rect::new(48, 38, 112, 81)),
        (gradient_stroke(GradientStyle::Radial, true, StrokePosition::Inside, 9.0), Rect::new(59, 49, 101, 70)),
        (gradient_stroke(GradientStyle::Linear, true, StrokePosition::Outside, 12.0), Rect::new(48, 38, 112, 81)),
        (gradient_stroke(GradientStyle::Linear, true, StrokePosition::Inside, 4.0), Rect::new(59, 49, 101, 70)),
        (gradient_stroke(GradientStyle::Linear, true, StrokePosition::Center, 3.0), Rect::new(58, 48, 102, 71)),
        (gradient_stroke(GradientStyle::Radial, false, StrokePosition::Outside, 12.0), Rect::new(-12, -12, 172, 132)),
        (gradient_stroke(GradientStyle::Linear, false, StrokePosition::Outside, 4.0), Rect::new(-4, -4, 164, 124)),
    ] {
        l.effects.items = vec![Effect::Stroke(st.clone())];
        d.layers = vec![l.clone()];
        assert_eq!(crate::stroke_frame(&d, &d.layers[0], &st), Some(want), "{st:?}");
    }
}

/// A black → white stroke `style` gradient at 0°, `align`ed with the layer or not.
fn gradient_stroke(style: GradientStyle, align: bool, position: StrokePosition, size: f32) -> StrokeFx {
    let gradient = Gradient {
        stops: vec![(0.0, Color::BLACK), (1.0, Color::WHITE)],
        opacity_stops: vec![],
        style,
        angle: 0.0,
        scale: 1.0,
        reverse: false,
        align,
        offset: (0.0, 0.0),
        color_stops: 0,
        source: None,
    };
    StrokeFx { common: FxCommon::new(BlendMode::Normal, 1.0), size, position, paint: FxPaint::Gradient(gradient) }
}

/// A gradient stroke's frame counts the shape's edge pixels covered by more than half as the
/// shape, those covered by less a pixel short of it (Reference kit stroke-frames: around a
/// 40 × 19 rectangle a 1 px ring of 45 % alpha leaves an Outside 4 stroke's frame 48 px wide, one
/// of 55 % widens it to 50; a 30 % spike above the rectangle leaves its top where it was, an
/// opaque one raises it a pixel).
#[test]
fn gradient_stroke_frames_follow_the_half_covered_edge() {
    let mut d = Document::with_background("s", Size::new(160, 120), ColorMode::Rgb, SampleType::U8, Color::WHITE);
    let st = gradient_stroke(GradientStyle::Linear, true, StrokePosition::Outside, 4.0);
    for (ring, spike, want) in [
        (0.45, 0.0, Rect::new(56, 46, 104, 73)),
        (0.55, 0.0, Rect::new(55, 45, 105, 74)),
        (0.0, 0.3, Rect::new(56, 46, 104, 73)),
        (0.0, 1.0, Rect::new(56, 45, 104, 73)),
    ] {
        let mut l = Layer::raster("rect", PixelFormat::RGBA8);
        let s = l.surface_mut().unwrap();
        if ring > 0.0 {
            s.fill_rect(Rect::new(59, 49, 101, 70), &[0.5, 0.5, 0.5, ring]);
        }
        s.fill_rect(Rect::new(60, 50, 100, 69), &[0.5, 0.5, 0.5, 1.0]);
        if spike > 0.0 {
            s.fill_rect(Rect::new(80, 49, 81, 50), &[0.5, 0.5, 0.5, spike]);
        }
        l.effects.items = vec![Effect::Stroke(st.clone())];
        d.layers = vec![l];
        assert_eq!(crate::stroke_frame(&d, &d.layers[0], &st), Some(want), "ring {ring} spike {spike}");
    }
}

/// On a partly covered edge pixel a Center stroke is one band laid over the pixel: a 1 px one
/// covers `1 − |a − ½|` of it and the layer shows through the rest, where an Inside or Outside
/// stroke fills its side of the edge (Reference kit soft-strokes: red over blue, green strokes).
#[test]
fn thin_center_strokes_lie_over_soft_edge_pixels() {
    let render_edge = |a: f32, position: StrokePosition| {
        let mut d = Document::with_background("t", Size::new(40, 30), ColorMode::Rgb, SampleType::U8, Color::rgb(0.0, 0.0, 1.0));
        let mut l = Layer::raster("soft", PixelFormat::RGBA8);
        let s = l.surface_mut().unwrap();
        s.fill_rect(Rect::new(10, 5, 30, 25), &[1.0, 0.0, 0.0, 1.0]);
        s.fill_rect(Rect::new(9, 5, 10, 25), &[1.0, 0.0, 0.0, a]);
        l.effects.items = vec![stroke(1.0, position, FxPaint::Color(Color::rgb(0.0, 1.0, 0.0)))];
        d.layers.push(l);
        px(&d, 9, 15)
    };
    for (a, want) in [(0.15, [13.0, 166.0, 76.0]), (0.35, [13.0, 217.0, 25.0]), (0.55, [7.0, 243.0, 5.0]), (0.85, [76.0, 166.0, 13.0])] {
        let p = render_edge(a, StrokePosition::Center);
        let want = [want[0] / 255.0, want[1] / 255.0, want[2] / 255.0, 1.0];
        assert!(close4(p, want), "alpha {a}: {p:?} want {want:?}");
    }
    // Inside: the stroke over the layer's share; Outside: beneath it, filling the rest.
    let p = render_edge(0.15, StrokePosition::Inside);
    assert!(close4(p, [0.0, 38.0 / 255.0, 217.0 / 255.0, 1.0]), "{p:?}");
    let p = render_edge(0.15, StrokePosition::Outside);
    assert!(close4(p, [38.0 / 255.0, 217.0 / 255.0, 0.0, 1.0]), "{p:?}");
}

/// A filled shape's effects take its path, whatever the fill's opacity; where the fill is opaque
/// the layer's own pixels (Reference's rasterization of that path, a fraction of a pixel from
/// ours) stand in for it, and under Align Edges the path is the one drawn (psd-tools
/// stroke-effects and shape-fx2).
#[test]
fn effect_shape_follows_the_path_and_an_opaque_fills_own_pixels() {
    let d = doc(40, 40);
    let raster_of = |sh: &ShapeLayer, x1: f64| {
        let mut r = sh.clone();
        r.path = Path::new(vec![Subpath::polygon(&[(10.0, 10.0), (x1, 10.0), (x1, 30.0), (10.0, 30.0)])]);
        photosplice_vector::render_shape(&r, PixelFormat::RGBA8, Rect::new(0, 0, 40, 40))
    };
    let at = |l: &Layer, x: i32| crate::layer_shape(&d, l, Rect::from_xywh(x, 20, 1, 1))[0];
    // The path ends half-way across column 30; the stored pixels a fifth of the way.
    let mut half_red = Color::rgb(1.0, 0.0, 0.0);
    half_red.alpha = 0.5;
    for (fill, want) in [(Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), 0.3), (Fill::Solid(half_red), 0.5)] {
        let l = shape(10.0, 30.5, fill, None);
        let LayerContent::Shape(mut sh) = l.content.clone() else { panic!("a shape") };
        sh.cache = Some(raster_of(&sh, 30.3));
        let l = Layer::new("shape", LayerContent::Shape(sh));
        // Give or take the sample column on the path's edge at 30.5 (Reference's 17 × 15 grid).
        assert!((at(&l, 30) - want).abs() <= 1.0 / 17.0, "{}: {}", want, at(&l, 30));
        assert!((at(&l, 20) - 1.0).abs() < 1e-6);
    }
    // Align Edges: the drawn path's coverage, not the stored one's.
    let l = shape(10.3, 30.3, Fill::Solid(half_red), None);
    let LayerContent::Shape(mut sh) = l.content.clone() else { panic!("a shape") };
    sh.align_edges = true;
    let drawn = photosplice_vector::path_coverage(&photosplice_vector::fill_path(&sh), Rect::from_xywh(10, 20, 1, 1))[0];
    let raw = photosplice_vector::path_coverage(&sh.path, Rect::from_xywh(10, 20, 1, 1))[0];
    assert!((drawn - raw).abs() > 0.1, "drawn {drawn} raw {raw}");
    let l = Layer::new("shape", LayerContent::Shape(sh));
    assert!((at(&l, 10) - drawn).abs() < 1e-4, "{} want {drawn}", at(&l, 10));
}

/// A stroke below 100 % or in another mode blends onto what lies beneath the layer, taking the
/// layer's place where it lies, whatever the layer's fill, mode, overlay or lower strokes
/// (Reference kit stroke-knockout: an orange layer on a (0.2, 0.6, 1) backdrop).
#[test]
fn inside_strokes_blend_onto_the_backdrop_not_the_layer() {
    let render_with = |fill: f32, blend: BlendMode, fx: Vec<Effect>| {
        let mut d = Document::with_background("t", Size::new(40, 40), ColorMode::Rgb, SampleType::U8, Color::rgb(0.2, 0.6, 1.0));
        let mut l = Layer::raster("rect", PixelFormat::RGBA8);
        l.surface_mut().unwrap().fill_rect(Rect::new(10, 10, 30, 30), &[1.0, 0.5, 0.0, 1.0]);
        l.fill_opacity = fill;
        l.blend = blend;
        l.effects.items = fx;
        d.layers.push(l);
        px(&d, 20, 10)
    };
    let st = |blend, opacity, size, color| {
        Effect::Stroke(StrokeFx { common: FxCommon::new(blend, opacity), size, position: StrokePosition::Inside, paint: FxPaint::Color(color) })
    };
    let green60 = || st(BlendMode::Normal, 0.6, 2.0, Color::rgb(0.0, 1.0, 0.0));
    let want = |v: [f32; 3]| [v[0] / 255.0, v[1] / 255.0, v[2] / 255.0, 1.0];
    for (name, p, w) in [
        ("plain", render_with(1.0, BlendMode::Normal, vec![green60()]), [20.0, 214.0, 102.0]),
        ("fill 50 %", render_with(0.5, BlendMode::Normal, vec![green60()]), [20.0, 214.0, 102.0]),
        ("multiply layer", render_with(1.0, BlendMode::Multiply, vec![green60()]), [20.0, 214.0, 102.0]),
        ("multiply stroke", render_with(1.0, BlendMode::Normal, vec![st(BlendMode::Multiply, 0.6, 2.0, Color::rgb(0.5, 0.5, 0.5))]), [36.0, 107.0, 179.0]),
        (
            "over a lower stroke",
            render_with(1.0, BlendMode::Normal, vec![green60(), st(BlendMode::Normal, 1.0, 5.0, Color::rgb(1.0, 0.0, 1.0))]),
            [20.0, 214.0, 102.0],
        ),
    ] {
        assert!(close4(p, want(w)), "{name}: {p:?}");
    }
}

/// A shape's vector stroke keeps full strength at a reduced layer Fill, which fades only the
/// interior; Opacity fades both (Reference 2022, 8-bit RGB: a 40 × 40 (60, 140, 220) document, a
/// red rectangle 10..30 with a 4 px black stroke, read at the centre (20, 20) and on the stroke,
/// x 11 for Inside and x 8 for Outside; clipped to a (120, 200, 80) base over rows 0..20, read at
/// (20, 11) and (20, 25)).
#[test]
fn shape_stroke_keeps_full_strength_at_reduced_fill() {
    let bg = Color::rgb(60.0 / 255.0, 140.0 / 255.0, 220.0 / 255.0);
    let make = |align: StrokeAlign, fill: f32, opacity: f32, clipped: bool| {
        let mut d = Document::with_background("t", Size::new(40, 40), ColorMode::Rgb, SampleType::U8, bg);
        if clipped {
            let mut base = Layer::raster("base", PixelFormat::RGBA8);
            base.surface_mut().unwrap().fill_rect(Rect::new(0, 0, 40, 20), &[120.0 / 255.0, 200.0 / 255.0, 80.0 / 255.0, 1.0]);
            d.layers.push(base);
        }
        let mut l = shape(10.0, 30.0, Fill::Solid(Color::rgb(1.0, 0.0, 0.0)), Some(ShapeStroke { width: 4.0, align, ..ShapeStroke::default() }));
        l.fill_opacity = fill;
        l.opacity = opacity;
        l.clipped = clipped;
        d.layers.push(l);
        d
    };
    let levels = |p: [f32; 4]| p.map(|v| (v * 255.0).round() as i32);
    let check = |d: &Document, at: (i32, i32), want: [i32; 3], what: &str| {
        let got = levels(px(d, at.0, at.1));
        assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() <= 1), "{what} at {at:?}: {got:?}, Reference {want:?}");
    };
    use StrokeAlign::{Inside, Outside};
    for (align, fill, opacity, centre, stroke_at, stroke) in [
        (Inside, 0.0, 1.0, [60, 140, 220], (11, 20), [0, 0, 0]),
        (Inside, 0.5, 1.0, [158, 70, 110], (11, 20), [0, 0, 0]),
        (Inside, 0.0, 0.5, [60, 140, 220], (11, 20), [30, 70, 110]),
        (Inside, 0.5, 0.5, [109, 105, 165], (11, 20), [30, 70, 110]),
        (Outside, 0.0, 1.0, [60, 140, 220], (8, 20), [0, 0, 0]),
        (Outside, 0.5, 1.0, [158, 70, 110], (8, 20), [0, 0, 0]),
    ] {
        let d = make(align, fill, opacity, false);
        let what = format!("{align:?} Fill {fill} Opacity {opacity}");
        check(&d, (20, 20), centre, &what);
        check(&d, stroke_at, stroke, &what);
    }
    for fill in [0.0, 0.5] {
        let d = make(Inside, fill, 1.0, true);
        check(&d, (20, 11), [0, 0, 0], &format!("clipped Fill {fill}, the stroke over the base"));
        check(&d, (20, 25), [60, 140, 220], &format!("clipped Fill {fill}, beyond the base"));
    }
}
