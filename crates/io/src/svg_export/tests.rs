use photosplice_color::{ColorMode, PixelFormat, SampleType};
use photosplice_doc::vector::{LineCap, LineJoin};
use photosplice_doc::{Adjustment, ShapeLayer, Size, VectorMask};

use super::*;

const W: u32 = 64;

fn doc() -> Document {
    Document::new("t.psd", Size::new(W, W), ColorMode::Rgb, SampleType::U8)
}

fn square(x0: f64, y0: f64, x1: f64, y1: f64, op: PathOp) -> Subpath {
    let mut s = Subpath::polygon(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)]);
    s.op = op;
    s
}

fn shape(name: &str, path: Path, fill: Option<Color>, stroke: Option<ShapeStroke>) -> Layer {
    let mut sh = ShapeLayer { path, fill: fill.map(Fill::Solid), stroke, ..Default::default() };
    sh.cache = Some(photosplice_vector::render_shape(&sh, PixelFormat::RGBA8, Rect::new(0, 0, W as i32, W as i32)));
    Layer::new(name, LayerContent::Shape(sh))
}

fn svg(d: &Document) -> String {
    String::from_utf8(export(d).unwrap().bytes).unwrap()
}

/// Pixels where the SVG, drawn by resvg, differs from our compositor's render of `d` by more than
/// anti-aliasing does.
fn bad_pixels(d: &Document) -> usize {
    let ours = photosplice_compose::flatten(d);
    let bytes = export(d).unwrap().bytes;
    let theirs = crate::svg::rasterize(&bytes, 1.0).unwrap();
    assert_eq!(theirs.px.len(), ours.px.len());
    ours.px
        .iter()
        .zip(&theirs.px)
        .filter(|(a, b)| {
            let pre = |p: &[f32; 4], i: usize| p[i] * p[3];
            (a[3] - b[3]).abs() > 0.3 || (0..3).any(|i| (pre(a, i) - pre(b, i)).abs() > 0.3)
        })
        .count()
}

#[test]
fn a_shape_is_a_named_path_with_its_fill_in_a_class() {
    let mut d = doc();
    d.layers.push(shape("Rectangle 1", Path::new(vec![square(8.0, 8.0, 40.0, 30.0, PathOp::Combine)]), Some(Color::rgb(1.0, 0.0, 0.0)), None));
    let s = svg(&d);
    assert!(s.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""), "{s}");
    assert!(s.contains("width=\"64\" height=\"64\" viewBox=\"0 0 64 64\""), "{s}");
    assert!(s.contains(".cls-1 { fill: #ff0000; }"), "{s}");
    assert!(s.contains("<path id=\"Rectangle_1\" data-name=\"Rectangle 1\" class=\"cls-1\" d=\"M8 8L40 8L40 30L8 30L8 8Z\"/>"), "{s}");
    assert!(!s.contains("<image"), "{s}");
    assert_eq!(bad_pixels(&d), 0);
}

#[test]
fn path_operations_draw_as_the_compositor_draws_them() {
    for op in [PathOp::Combine, PathOp::Subtract, PathOp::Intersect, PathOp::Exclude] {
        let mut d = doc();
        // The second square drawn the other way: Combine still unites them.
        let mut b = square(24.0, 24.0, 56.0, 56.0, op);
        b.knots.reverse();
        d.layers.push(shape("s", Path::new(vec![square(8.0, 8.0, 40.0, 40.0, PathOp::Combine), b]), Some(Color::rgb(0.0, 0.5, 1.0)), None));
        let s = svg(&d);
        assert!(!s.contains("<image"), "{op:?}: {s}");
        assert_eq!(bad_pixels(&d), 0, "{op:?}: {s}");
    }
}

#[test]
fn strokes_keep_their_side_width_caps_and_dashes() {
    for align in [StrokeAlign::Center, StrokeAlign::Inside, StrokeAlign::Outside] {
        let mut d = doc();
        let stroke = ShapeStroke { width: 6.0, paint: Fill::Solid(Color::rgb(0.0, 0.0, 1.0)), align, ..Default::default() };
        d.layers.push(shape("s", Path::new(vec![square(16.0, 16.0, 48.0, 48.0, PathOp::Combine)]), Some(Color::rgb(1.0, 1.0, 0.0)), Some(stroke)));
        let s = svg(&d);
        assert!(s.contains("<g id=\"s\">"), "{align:?}: {s}");
        let bad = bad_pixels(&d);
        assert!(bad <= 8, "{align:?}: {bad} px differ\n{s}");
    }
    let mut d = doc();
    let stroke = ShapeStroke {
        width: 2.0,
        paint: Fill::Solid(Color::rgba(0.0, 0.0, 0.0, 1.0)),
        opacity: 0.5,
        cap: LineCap::Round,
        join: LineJoin::Bevel,
        dashes: vec![2.0, 1.0],
        dash_offset: 1.0,
        ..Default::default()
    };
    d.layers.push(shape("dashed", Path::new(vec![square(8.0, 8.0, 40.0, 40.0, PathOp::Combine)]), None, Some(stroke)));
    let s = svg(&d);
    assert!(
        s.contains("fill: none; stroke: #000000; stroke-width: 2px; stroke-opacity: 0.5; stroke-linecap: round; stroke-linejoin: bevel; stroke-dasharray: 4 2; stroke-dashoffset: 2;"),
        "{s}"
    );
}

#[test]
fn pixels_and_adjustments_are_embedded_images_and_hidden_layers_are_left_out() {
    let mut d = doc();
    let mut sf = photosplice_raster::Surface::new(d.pixel_format());
    sf.fill_rect(Rect::new(10, 12, 30, 20), &[0.2, 0.6, 0.4, 1.0]);
    let mut pixels = Layer::new("Layer 1", LayerContent::Raster(sf));
    pixels.opacity = 0.5;
    d.layers.push(pixels);
    let mut hidden = shape("Hidden", Path::new(vec![square(0.0, 0.0, 64.0, 64.0, PathOp::Combine)]), Some(Color::rgb(1.0, 0.0, 0.0)), None);
    hidden.visible = false;
    d.layers.push(hidden);
    d.layers.push(shape("Top", Path::new(vec![square(40.0, 40.0, 60.0, 60.0, PathOp::Combine)]), Some(Color::rgb(0.0, 0.0, 0.0)), None));
    let s = svg(&d);
    // Trimmed to the pixels, the layer's opacity on the element.
    assert!(
        s.contains(
            "<image id=\"Layer_1\" data-name=\"Layer 1\" style=\"opacity: 0.5\" x=\"10\" y=\"12\" width=\"20\" height=\"8\" xlink:href=\"data:image/png;base64,"
        ),
        "{s}"
    );
    assert!(!s.contains("Hidden"), "{s}");
    assert!(s.contains("<path id=\"Top\""), "{s}");
    assert_eq!(bad_pixels(&d), 0);
    // An adjustment flattens itself and everything below it into one image; the shape above stays.
    d.layers.insert(2, Layer::new("Invert 1", LayerContent::Adjustment(Adjustment::Invert)));
    let s = svg(&d);
    assert_eq!(s.matches("<image").count(), 1, "{s}");
    assert!(s.contains("<path id=\"Top\""), "{s}");
    assert_eq!(bad_pixels(&d), 0);
    assert_eq!(export(&d).unwrap().warnings.len(), 1);
}

#[test]
fn groups_fill_layers_and_blend_modes() {
    let mut d = doc();
    let mut fill = Layer::new("Color Fill 1", LayerContent::Fill(Fill::Solid(Color::rgb(0.0, 1.0, 0.0))));
    fill.vector_mask = Some(VectorMask::new(Path::new(vec![square(4.0, 4.0, 20.0, 20.0, PathOp::Combine)])));
    let mut top = shape("Multiply", Path::new(vec![square(10.0, 10.0, 30.0, 30.0, PathOp::Combine)]), Some(Color::rgb(1.0, 0.0, 1.0)), None);
    top.blend = BlendMode::Multiply;
    let mut group = Layer::new(
        "Group 1",
        LayerContent::Group(photosplice_doc::Group {
            children: vec![fill, top],
            expanded: false,
            artboard: None,
            divider_blocks: Vec::new(),
            frame_stroke: None,
        }),
    );
    group.opacity = 0.8;
    group.blend = BlendMode::PassThrough;
    d.layers.push(group);
    let s = svg(&d);
    assert!(s.contains("<g id=\"Group_1\" data-name=\"Group 1\" style=\"opacity: 0.8\">"), "{s}");
    assert!(s.contains("<path id=\"Color_Fill_1\""), "{s}");
    assert!(s.contains("style=\"mix-blend-mode: multiply\""), "{s}");
    assert_eq!(bad_pixels(&d), 0, "{s}");
    // A blend mode CSS lacks draws with the pixels below it: an image.
    if let LayerContent::Group(g) = &mut d.layers[0].content {
        g.children[1].blend = BlendMode::LinearBurn;
    }
    let s = svg(&d);
    assert!(s.contains("<image"), "{s}");
}

/// Type in one colour is its glyph outlines; in two colours it is an image.
#[test]
fn type_in_one_colour_is_its_glyph_outlines() {
    let mut d = Document::new("t.psd", Size::new(160, W), ColorMode::Rgb, SampleType::U8);
    let mut t = photosplice_doc::TextLayer {
        text: "Hello".into(),
        size_pt: 36.0,
        color: Color::rgb(0.8, 0.1, 0.1),
        transform: photosplice_geom::Affine::translate(8.0, 44.0),
        ..Default::default()
    };
    photosplice_text::shared().lock().unwrap().render_layer(&mut t, d.resolution_dpi, d.pixel_format());
    d.layers.push(Layer::new("Hello", LayerContent::Text(t.clone())));
    let s = svg(&d);
    assert!(s.contains("<path id=\"Hello\" class=\"cls-1\" d=\"M"), "{s}");
    assert!(s.contains(".cls-1 { fill: #cc1a1a; }"), "{s}");
    // Within the anti-aliasing of the glyph edges.
    let ours = photosplice_compose::flatten(&d);
    let inked = ours.px.iter().filter(|p| p[3] > 0.5).count();
    let bad = bad_pixels(&d);
    assert!(inked > 200 && bad * 50 < inked, "{bad} of {inked} px differ");
    // Two colours: an image.
    t.runs = vec![
        photosplice_doc::text::TextRun {
            len: 2,
            style: photosplice_doc::text::CharStyle { size_pt: 36.0, color: Color::rgb(0.0, 0.0, 1.0), ..Default::default() },
        },
        photosplice_doc::text::TextRun {
            len: 3,
            style: photosplice_doc::text::CharStyle { size_pt: 36.0, color: Color::rgb(0.8, 0.1, 0.1), ..Default::default() },
        },
    ];
    d.layers[0].content = LayerContent::Text(t);
    assert!(svg(&d).contains("<image id=\"Hello\""));
}

#[test]
fn names_become_unique_xml_ids_and_text_is_escaped() {
    let mut d = doc();
    for name in ["a \"<b>\" & c", "a \"<b>\" & c", "1st", ""] {
        d.layers.push(shape(name, Path::new(vec![square(1.0, 1.0, 5.0, 5.0, PathOp::Combine)]), Some(Color::rgb(0.0, 0.0, 0.0)), None));
    }
    let s = svg(&d);
    assert!(s.contains("id=\"a___b_____c\" data-name=\"a &quot;&lt;b&gt;&quot; &amp; c\""), "{s}");
    assert!(s.contains("id=\"a___b_____c-2\""), "{s}");
    assert!(s.contains("id=\"_1st\" data-name=\"1st\""), "{s}");
    assert!(s.contains("id=\"_\" data-name=\"\""), "{s}");
    // It parses back.
    assert!(crate::svg::rasterize(s.as_bytes(), 1.0).is_ok());
}

#[test]
fn empty_documents_and_shapes_export_without_error() {
    let mut d = doc();
    assert!(svg(&d).contains("viewBox=\"0 0 64 64\""));
    d.layers.push(shape("empty", Path::new(Vec::new()), Some(Color::rgb(0.0, 0.0, 0.0)), None));
    d.layers.push(Layer::new("blank", LayerContent::Raster(photosplice_raster::Surface::new(d.pixel_format()))));
    let s = svg(&d);
    assert!(!s.contains("<image") && !s.contains("<path"), "{s}");
}

#[test]
fn base64_and_numbers() {
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    assert_eq!(num(1.0), "1");
    assert_eq!(num(0.12345), "0.123");
    assert_eq!(num(-0.0001), "0");
    assert_eq!(num(f64::NAN), "0");
}
