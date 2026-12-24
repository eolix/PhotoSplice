//! Vector data ⇄ PSD: synthetic round trips of paths, shape layers and vector masks, plus a
//! corpus check (`corpus/psd`, feature `corpus`) that compares our rasterization
//! of every plain shape layer with the pixels Photoshop stored for it.

#[cfg(feature = "corpus")]
use std::path::{Path as FsPath, PathBuf};
#[cfg(feature = "corpus")]
use std::sync::Arc;

use photosplice_color::{Color, ColorMode, SampleType};
use photosplice_doc::{
    Document, Fill, Knot, Layer, LayerContent, LineCap, LineJoin, LiveShape, NamedPath, Path, PathOp, ShapeLayer, ShapeStroke, Size, StrokeAlign, Subpath,
    VectorMask,
};
use photosplice_geom::{Point, Rect};
use photosplice_io::*;
#[cfg(feature = "corpus")]
use photosplice_psd::PsdFile;

fn roundtrip(d: &Document) -> Document {
    let r = export(d, "x.psd", &ExportOptions::default()).unwrap();
    import("x.psd", &r.bytes).unwrap().document
}

/// Coordinates on a 64-px grid are exact in PSD's 8.24 fixed point for a 256-px canvas.
fn path() -> Path {
    Path::new(vec![
        Subpath {
            closed: true,
            op: PathOp::Combine,
            knots: vec![
                Knot::corner(16.0, 16.0),
                Knot::smooth(Point::new(128.0, 32.0), Point::new(96.0, 16.0), Point::new(160.0, 48.0)),
                Knot::corner(64.0, 192.0),
            ],
        },
        Subpath::polygon(&[(32.0, 32.0), (64.0, 32.0), (64.0, 64.0)]).with_op(PathOp::Subtract),
        Subpath::polyline(&[(200.0, 10.0), (250.0, 60.0)]).with_op(PathOp::Exclude),
    ])
}

fn doc() -> Document {
    Document::with_background("v", Size::new(256, 256), ColorMode::Rgb, SampleType::U8, Color::WHITE)
}

fn shape_layer(sh: ShapeLayer) -> Layer {
    let mut sh = sh;
    sh.cache = Some(photosplice_vector::render_shape(&sh, photosplice_color::PixelFormat::RGBA8, Rect::new(0, 0, 256, 256)));
    Layer::new("Shape", LayerContent::Shape(sh))
}

#[test]
fn saved_paths_work_path_and_clipping_roundtrip() {
    let mut d = doc();
    d.paths.push(NamedPath { name: "Outline".into(), path: path(), psd_raw: None });
    let mut inv = path();
    inv.inverted = true;
    d.paths.push(NamedPath { name: "Inverted".into(), path: inv, psd_raw: None });
    d.work_path = Some(Path::new(vec![Subpath::polygon(&[(0.0, 0.0), (128.0, 0.0), (128.0, 128.0)])]));
    d.clipping_path = Some(photosplice_doc::ClippingPath { name: "Outline".into(), flatness: 0.0 });
    let b = roundtrip(&d);
    assert_eq!(b.paths.len(), 2);
    assert_eq!(b.paths[0].name, "Outline");
    assert_eq!(b.paths[0].path, d.paths[0].path);
    assert_eq!(b.paths[1].path, d.paths[1].path);
    assert_eq!(b.work_path, d.work_path);
    assert_eq!(b.clipping_path.as_ref().map(|c| c.name.as_str()), Some("Outline"));
    // Unedited paths are written back byte-identical; edited ones are regenerated.
    let raw0 = b.paths[0].psd_raw.clone().unwrap();
    let mut b2 = b.clone();
    b2.paths[1].path.subpaths.pop();
    let c = roundtrip(&b2);
    assert_eq!(c.paths[0].psd_raw.as_deref(), Some(&*raw0));
    assert_eq!(c.paths[1].path, b2.paths[1].path);
    // Removing the clipping path drops the preserved resource.
    let mut b3 = c.clone();
    b3.clipping_path = None;
    assert!(roundtrip(&b3).clipping_path.is_none());
}

#[test]
fn shape_layer_typed_roundtrip() {
    let mut d = doc();
    let sh = ShapeLayer {
        path: path(),
        fill: Some(Fill::Solid(Color::rgb(1.0, 0.0, 0.0))),
        stroke: Some(ShapeStroke {
            width: 4.0,
            paint: Fill::Solid(Color::rgb(0.0, 0.0, 1.0)),
            opacity: 0.5,
            align: StrokeAlign::Inside,
            cap: LineCap::Round,
            join: LineJoin::Round,
            miter_limit: 100.0,
            dashes: vec![2.0, 1.0],
            dash_offset: 0.0,
        }),
        live: None,
        ..Default::default()
    };
    d.layers.push(shape_layer(sh.clone()));
    let mut ell = ShapeLayer {
        path: photosplice_vector::shapes::ellipse(64.0, 64.0, 128.0, 64.0),
        fill: None,
        stroke: Some(ShapeStroke::default()),
        live: Some(LiveShape::Ellipse { rect: [64.0, 64.0, 128.0, 64.0] }),
        ..Default::default()
    };
    ell.path.subpaths[0].op = PathOp::Combine;
    d.layers.push(shape_layer(ell.clone()));
    let b = roundtrip(&d);
    let LayerContent::Shape(s) = &b.layers[1].content else { panic!("not a shape") };
    assert_eq!(s.path, sh.path);
    assert_eq!(s.fill, sh.fill);
    let st = s.stroke.as_ref().unwrap();
    let want = sh.stroke.as_ref().unwrap();
    assert_eq!((st.width, st.align, st.cap, st.join, &st.dashes), (want.width, want.align, want.cap, want.join, &want.dashes));
    assert!((st.opacity - 0.5).abs() < 1e-6);
    assert!(s.cache.is_some());
    let LayerContent::Shape(e) = &b.layers[2].content else { panic!() };
    assert_eq!(e.fill, None);
    assert_eq!(e.live, ell.live);
    // Kappa handles are quantized to PSD's 8.24 fixed point (1/65536 of 256 px).
    let pts = |p: &Path| p.subpaths.iter().flat_map(|s| s.knots.iter().flat_map(|k| [k.anchor, k.in_ctrl, k.out_ctrl])).collect::<Vec<_>>();
    for (a, b) in pts(&e.path).iter().zip(pts(&ell.path)) {
        assert!((a.x - b.x).abs() < 1e-4 && (a.y - b.y).abs() < 1e-4);
    }
    // A second round trip keeps every vector block byte-identical.
    let c = roundtrip(&b);
    for i in 1..3 {
        let keys = |l: &Layer| {
            l.psd_blocks.iter().filter(|(k, _)| matches!(k, b"vmsk" | b"vsms" | b"vstk" | b"vogk" | b"vscg" | b"SoCo")).cloned().collect::<Vec<_>>()
        };
        assert_eq!(keys(&c.layers[i]), keys(&b.layers[i]), "layer {i}");
    }
}

/// A shape painted with patterns (fill and stroke, with scale, angle, phase and link) survives a
/// PSD save and load: the paints come back from `vscg` / `vstk`, the pattern from the document's
/// `Patt` block, the effects reference point (`fxrp`) the pattern tiles from with them, so the
/// shape redraws exactly as it was saved.
#[test]
fn pattern_painted_shapes_roundtrip_with_their_patterns() {
    use photosplice_compose::shape_paint::{ShapePatterns, render_layer_shape};
    let mut tile = photosplice_doc::Surface::new(photosplice_color::PixelFormat::new(ColorMode::Rgb, SampleType::U8, false));
    tile.fill_rect(Rect::new(0, 0, 8, 8), &[0.9, 0.2, 0.1]);
    tile.fill_rect(Rect::new(0, 0, 4, 4), &[0.1, 0.3, 0.8]);
    let pat = photosplice_doc::Pattern::new("Quarters", tile, 8, 8);
    let paint = |scale: f32, angle: f32, link: bool, phase: (f32, f32)| Fill::Pattern { name: pat.name.clone(), scale, id: pat.id.clone(), angle, link, phase };
    let mut d = doc();
    d.patterns.push(pat.clone());
    let sh = ShapeLayer {
        path: Path::new(vec![Subpath::polygon(&[(32.0, 32.0), (160.0, 32.0), (160.0, 128.0), (32.0, 128.0)])]),
        fill: Some(paint(0.5, 30.0, true, (3.0, -2.0))),
        stroke: Some(ShapeStroke { width: 6.0, paint: paint(1.0, 0.0, false, (0.0, 0.0)), align: StrokeAlign::Outside, ..ShapeStroke::default() }),
        ..Default::default()
    };
    let mut l = Layer::new("Patterned", LayerContent::Shape(sh.clone()));
    l.effects.reference = Some((5.0, 7.0));
    let pixels = render_layer_shape(&d, &l).unwrap();
    assert!(!pixels.content_bounds().is_empty(), "the patterns paint");
    if let LayerContent::Shape(s) = &mut l.content {
        s.cache = Some(pixels.clone());
    }
    d.layers.push(l);
    let b = roundtrip(&d);
    assert!(b.patterns.iter().any(|p| p.id == pat.id && p.width == 8 && p.height == 8), "pattern saved in Patt");
    let back = &b.layers[1];
    let LayerContent::Shape(s) = &back.content else { panic!("not a shape") };
    assert_eq!(s.fill, sh.fill);
    assert_eq!(s.stroke.as_ref().map(|s| &s.paint), sh.stroke.as_ref().map(|s| &s.paint));
    assert_eq!(back.effects.reference, Some((5.0, 7.0)));
    // Redrawn from what was read: the same pixels as saved.
    let redrawn = photosplice_compose::shape_paint::render_shape(s, b.pixel_format(), b.bounds(), ShapePatterns::of(&b, back));
    let r = Rect::new(0, 0, 256, 256);
    let (mut want, mut got) = (vec![[0.0f32; 4]; 256 * 256], vec![[0.0f32; 4]; 256 * 256]);
    pixels.read_rgba_into(r, &mut want);
    redrawn.read_rgba_into(r, &mut got);
    let worst = want.iter().zip(&got).map(|(a, b)| (0..4).map(|k| (a[k] - b[k]).abs()).fold(0.0f32, f32::max)).fold(0.0f32, f32::max);
    assert!(worst < 1.5 / 255.0, "redraw differs by {}", worst * 255.0);
    // And the stored layer pixels are that rendering.
    let stored = s.cache.as_ref().unwrap();
    let mut st = vec![[0.0f32; 4]; 256 * 256];
    stored.read_rgba_into(r, &mut st);
    assert_eq!(st.iter().filter(|p| p[3] > 0.0).count(), want.iter().filter(|p| p[3] > 0.0).count());
}

/// A translucent solid fill and stroke colour survive a PSD save and load (the fill's alpha in
/// `pcAl`, the stroke's folded into its opacity for Reference and unfolded on read), and a
/// redraw keeps them.
#[test]
fn rectangle_appearance_alphas_survive_psd_and_redraw() {
    let mut d = doc();
    let sh = ShapeLayer {
        path: photosplice_vector::shapes::rect(16.0, 16.0, 128.0, 96.0),
        fill: Some(Fill::Solid(Color::rgba(1.0, 0.0, 0.0, 0.5))),
        stroke: Some(ShapeStroke { width: 4.0, paint: Fill::Solid(Color::rgba(0.0, 0.0, 1.0, 0.4)), opacity: 0.5, ..ShapeStroke::default() }),
        live: Some(LiveShape::Rect { rect: [16.0, 16.0, 128.0, 96.0], radii: [0.0; 4] }),
        ..Default::default()
    };
    let before = photosplice_vector::render_shape(&sh, photosplice_color::PixelFormat::RGBA8, Rect::new(0, 0, 256, 256));
    d.layers.push(shape_layer(sh));
    let b = roundtrip(&d);
    let LayerContent::Shape(s) = &b.layers[1].content else { panic!("not a shape") };
    let Fill::Solid(fill) = s.fill.as_ref().unwrap() else { panic!("solid fill") };
    assert!((fill.alpha - 0.5).abs() < 1e-4, "fill appearance alpha {}", fill.alpha);
    let st = s.stroke.as_ref().unwrap();
    let Fill::Solid(stroke_c) = &st.paint else { panic!("solid stroke") };
    assert!((stroke_c.alpha - 0.4).abs() < 1e-4, "stroke colour alpha {}", stroke_c.alpha);
    assert!((st.opacity - 0.5).abs() < 1e-4, "stroke opacity {}", st.opacity);
    let after = photosplice_vector::render_shape(s, photosplice_color::PixelFormat::RGBA8, Rect::new(0, 0, 256, 256));
    for (x, y) in [(60, 60), (16, 50), (14, 50)] {
        let (p, q) = (before.rgba(x, y), after.rgba(x, y));
        assert!(p.iter().zip(&q).all(|(a, b)| (a - b).abs() < 2e-3), "({x}, {y}): {p:?} != {q:?}");
    }
}

#[test]
fn custom_stroke_styles_roundtrip_through_psd_vstk() {
    for align in [StrokeAlign::Inside, StrokeAlign::Center, StrokeAlign::Outside] {
        for (cap, join) in [(LineCap::Butt, LineJoin::Miter), (LineCap::Round, LineJoin::Round), (LineCap::Square, LineJoin::Bevel)] {
            for depth in [SampleType::U8, SampleType::U16, SampleType::F32] {
                let mut d = doc();
                d.depth = depth;
                let want = ShapeStroke {
                    width: 5.0,
                    paint: Fill::Solid(Color::rgb(0.0, 0.0, 1.0)),
                    opacity: 0.5,
                    align,
                    cap,
                    join,
                    miter_limit: 2.0,
                    dashes: vec![0.0, 2.0, 4.0, 1.0],
                    dash_offset: -0.5,
                };
                let sh = ShapeLayer {
                    path: Path::new(vec![Subpath::polygon(&[(32.0, 32.0), (160.0, 32.0), (96.0, 160.0)])]),
                    stroke: Some(want.clone()),
                    ..Default::default()
                };
                d.layers.push(shape_layer(sh.clone()));
                let back = roundtrip(&d);
                let LayerContent::Shape(result) = &back.layers[1].content else { panic!("not a shape") };
                assert_eq!(result.stroke.as_ref().unwrap(), &want);
                let clip = d.bounds();
                let before = photosplice_vector::CompiledShape::new(&sh, 0.01, clip).render_rgba(clip);
                let after = photosplice_vector::CompiledShape::new(result, 0.01, clip).render_rgba(clip);
                assert_eq!(before, after);
            }
        }
    }
}

/// A shape layer's Density and Feather live in the PSD mask parameters, as Reference writes a
/// shape's vector-mask density and feather; with and without a vector stroke (our export writes a
/// `vstk` either way), at 8 and 16 bits, the shape comes back a shape with both and renders its
/// soft fill again.
#[test]
fn shape_density_and_feather_roundtrip_through_mask_parameters() {
    let square = Path::new(vec![Subpath::polygon(&[(64.0, 64.0), (192.0, 64.0), (192.0, 192.0), (64.0, 192.0)])]);
    for depth in [SampleType::U8, SampleType::U16] {
        for stroke in [None, Some(ShapeStroke { width: 2.0, ..ShapeStroke::default() })] {
            let mut d = Document::with_background("v", Size::new(256, 256), ColorMode::Rgb, depth, Color::WHITE);
            let mut sh = ShapeLayer {
                path: square.clone(),
                fill: Some(Fill::Solid(Color::BLACK)),
                stroke: stroke.clone(),
                density: 0.5,
                feather: 6.0,
                ..ShapeLayer::default()
            };
            sh.cache = Some(photosplice_vector::render_shape(&sh, d.pixel_format(), d.bounds()));
            d.layers.push(Layer::new("Shape", LayerContent::Shape(sh)));
            let bytes = export(&d, "x.psd", &ExportOptions::default()).unwrap().bytes;
            let file = photosplice_psd::PsdFile::from_bytes(&bytes).unwrap();
            let rec = file.layers().last().unwrap();
            let p = rec.layer_mask().and_then(|m| m.parameters).expect("mask parameters");
            assert_eq!((p.vector_density, p.vector_feather), (Some(128), Some(6.0)), "{depth:?}");
            assert!(rec.channel(-2).is_none(), "no user mask channel");
            let b = import("x.psd", &bytes).unwrap().document;
            let LayerContent::Shape(back) = &b.layers[1].content else { panic!("{depth:?} {stroke:?}: {}", b.layers[1].content.kind_name()) };
            assert_eq!((back.density, back.feather), (128.0 / 255.0, 6.0), "{depth:?} {stroke:?}");
            assert_eq!(back.stroke, stroke);
            assert!(b.layers[1].mask.is_none() && b.layers[1].vector_mask.is_none());
            let f = photosplice_compose::flatten(&b);
            assert!(f.get(128, 128)[0] < 0.01, "inside: black");
            assert!((f.get(4, 4)[0] - 127.0 / 255.0).abs() < 0.01, "{depth:?}: beyond the path at half density: {:?}", f.get(4, 4));
        }
    }
    // Defaults write no parameters.
    let mut d = doc();
    d.layers.push(shape_layer(ShapeLayer { path: square, fill: Some(Fill::Solid(Color::BLACK)), ..ShapeLayer::default() }));
    let bytes = export(&d, "x.psd", &ExportOptions::default()).unwrap().bytes;
    let file = photosplice_psd::PsdFile::from_bytes(&bytes).unwrap();
    assert!(file.layers().last().unwrap().layer_mask().and_then(|m| m.parameters).is_none());
    let LayerContent::Shape(back) = &import("x.psd", &bytes).unwrap().document.layers[1].content else { panic!("a shape") };
    assert_eq!((back.density, back.feather), (1.0, 0.0));
}

#[test]
fn vector_mask_roundtrip_and_removal() {
    let mut d = doc();
    let mut l = Layer::raster("pix", d.pixel_format());
    l.surface_mut().unwrap().fill_rect(Rect::new(0, 0, 256, 256), &[0.0, 0.0, 0.0, 1.0]);
    let mut vm = VectorMask::new(Path::new(vec![Subpath::polygon(&[(0.0, 0.0), (128.0, 0.0), (128.0, 256.0), (0.0, 256.0)])]));
    vm.linked = false;
    l.vector_mask = Some(vm.clone());
    d.layers.push(l);
    let b = roundtrip(&d);
    assert_eq!(b.layers[1].vector_mask.as_ref(), Some(&vm));
    assert!(b.layers[1].psd_blocks.iter().any(|(k, _)| k == b"vmsk"));
    // The composite honours it (left half black, right half white).
    let f = photosplice_compose::flatten(&b);
    assert!(f.get(10, 10)[0] < 0.01 && f.get(200, 10)[0] > 0.99);
    // Removing the vector mask removes the block.
    let mut c = b.clone();
    c.layers[1].vector_mask = None;
    let e = roundtrip(&c);
    assert!(e.layers[1].vector_mask.is_none());
    assert!(!e.layers[1].psd_blocks.iter().any(|(k, _)| k == b"vmsk" || k == b"vsms"));
    // Groups carry vector masks too.
    let mut g = doc();
    let mut grp = Layer::group("G", vec![Layer::raster("in", g.pixel_format())]);
    grp.vector_mask = Some(vm);
    g.layers.push(grp);
    assert!(roundtrip(&g).layers[1].vector_mask.is_some());
}

#[cfg(feature = "corpus")]
fn collect(dir: &FsPath, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("psd") || e.eq_ignore_ascii_case("psb")) {
            out.push(p);
        }
    }
}

/// Every plain shape layer in the corpus (solid fill, no stroke, no effects, visible fill):
/// our fill coverage vs the alpha of Photoshop's pixels. Reported; asserted loosely.
#[cfg(feature = "corpus")]
#[test]
fn corpus_shape_coverage_matches_photoshop() {
    let root = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/psd");
    assert!(root.is_dir(), "{} is missing: run `cargo xtask corpus --all`", root.display());
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    let (mut n, mut good) = (0, 0);
    for p in &files {
        let name = p.strip_prefix(&root).unwrap_or(p).display().to_string();
        let bytes = std::fs::read(p).unwrap_or_default();
        let Ok(file) = PsdFile::from_bytes(&bytes) else { continue };
        let (d, _) = psd_to_document(&file);
        for (_, _, l) in d.walk() {
            let LayerContent::Shape(sh) = &l.content else { continue };
            let Some(cache) = &sh.cache else { continue };
            if sh.stroke.is_some() || !matches!(sh.fill, Some(Fill::Solid(_))) || !l.effects.items.is_empty() || sh.path.is_empty() {
                continue;
            }
            let r =
                cache.content_bounds().union(&photosplice_vector::fill_rasterizer(&sh.path, 0.01).pixel_bounds().unwrap_or(Rect::EMPTY)).intersect(&d.bounds());
            if r.is_empty() {
                continue;
            }
            let ours = photosplice_vector::path_coverage(&sh.path, r);
            let mut theirs = vec![[0.0f32; 4]; ours.len()];
            cache.read_rgba_into(r, &mut theirs);
            let (mut inter, mut uni, mut max) = (0.0f64, 0.0f64, 0.0f32);
            for (a, b) in ours.iter().zip(&theirs) {
                inter += f64::from(a.min(b[3]));
                uni += f64::from(a.max(b[3]));
                max = max.max((a - b[3]).abs());
            }
            let iou = inter / uni.max(1e-9);
            n += 1;
            if iou > 0.97 {
                good += 1;
            }
            eprintln!("{name:<55} {:<20} IoU {iou:.4} max {max:.3} subpaths {}", l.name.chars().take(20).collect::<String>(), sh.path.subpaths.len());
        }
    }
    eprintln!("vector corpus: {good}/{n} plain shape layers with IoU > 0.97");
    assert!(n == 0 || good * 10 >= n * 9, "{good}/{n}");
}

/// (layer name, block key, data).
#[cfg(feature = "corpus")]
type NamedBlock = (String, [u8; 4], Arc<Vec<u8>>);

/// Unedited corpus shapes and vector masks export with byte-identical vector blocks.
#[cfg(feature = "corpus")]
#[test]
fn corpus_vector_blocks_survive_roundtrip() {
    let root = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/psd");
    assert!(root.is_dir(), "{} is missing: run `cargo xtask corpus --all`", root.display());
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    let keys: [&[u8; 4]; 6] = [b"vmsk", b"vsms", b"vogk", b"vstk", b"vscg", b"SoCo"];
    let mut checked = 0;
    for p in &files {
        let bytes = std::fs::read(p).unwrap_or_default();
        let Ok(file) = PsdFile::from_bytes(&bytes) else { continue };
        let (d, _) = psd_to_document(&file);
        let Ok(out) = export(&d, "x.psd", &ExportOptions::default()) else { continue };
        let back = PsdFile::from_bytes(&out.bytes).unwrap();
        let blocks = |f: &PsdFile| -> Vec<NamedBlock> {
            f.layers()
                .iter()
                .flat_map(|l| {
                    let n = l.name();
                    l.blocks.iter().filter(|b| keys.contains(&&b.key)).map(move |b| (n.clone(), b.key, Arc::new(b.data.clone())))
                })
                .collect()
        };
        let (a, b) = (blocks(&file), blocks(&back));
        checked += a.len();
        let summary = |v: &[NamedBlock]| v.iter().map(|(n, k, d)| format!("{n}/{}:{}", String::from_utf8_lossy(k), d.len())).collect::<Vec<_>>();
        for x in &a {
            assert!(
                b.contains(x),
                "{}: {}/{} changed or missing; before {:?} after {:?}",
                p.display(),
                x.0,
                String::from_utf8_lossy(&x.1),
                summary(&a),
                summary(&b)
            );
        }
        // Saved paths too.
        for r in file.resources.iter().filter(|r| (2000..=2997).contains(&r.id)) {
            assert!(back.resources.iter().any(|q| q.id == r.id && q.data == r.data), "{}: path resource {}", p.display(), r.id);
        }
    }
    eprintln!("vector corpus: {checked} vector blocks byte-identical after round trip");
}

/// #1281: a shape saved by an earlier writer keeps its fill in `vscg` and also in a standalone
/// `SoCo`/`GdFl` block. After the fill is edited, PSD and PSB saves hold the edited fill in `vscg`
/// alone: the standalone block, which would still hold the old fill, is dropped.
#[test]
fn vscg_shape_drops_a_stale_standalone_fill_block() {
    use photosplice_doc::GradientStyle;
    let (red, blue, green) = (Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 0.0, 1.0), Color::rgb(0.0, 1.0, 0.0));
    let gradient = Fill::gradient(vec![(0.0, red), (1.0, blue)], 45.0, 0.5, GradientStyle::Radial, true);
    for (fill, edited) in [(Fill::Solid(red), Fill::Solid(blue)), (gradient, Fill::Solid(green))] {
        let mut d = doc();
        let mut layer = shape_layer(ShapeLayer { path: path(), fill: Some(fill.clone()), ..Default::default() });
        layer.psd_blocks.push((*b"vscg", std::sync::Arc::new(photosplice_io::vector_map::vscg_bytes(&fill))));
        let (key, mut stale) = photosplice_io::blocks::write_fill(&fill);
        stale.resize(stale.len().next_multiple_of(4), 0);
        layer.psd_blocks.push((key, std::sync::Arc::new(stale)));
        let LayerContent::Shape(s) = &mut layer.content else { panic!("not a shape") };
        s.fill = Some(edited.clone());
        s.cache = Some(photosplice_vector::render_shape(s, photosplice_color::PixelFormat::RGBA8, Rect::new(0, 0, 256, 256)));
        let at = d.layers.len();
        d.layers.push(layer);
        for psb in [false, true] {
            let name = if psb { "x.psb" } else { "x.psd" };
            let out = export(&d, name, &ExportOptions { force_psb: psb, ..Default::default() }).unwrap();
            let f = photosplice_psd::PsdFile::from_bytes(&out.bytes).unwrap();
            let l = f.layers().iter().find(|l| l.name() == "Shape").expect("shape record");
            let fills: Vec<_> = l.blocks.iter().filter(|b| matches!(&b.key, b"vscg" | b"SoCo" | b"GdFl" | b"PtFl")).collect();
            assert_eq!(fills.iter().map(|b| b.key).collect::<Vec<_>>(), vec![*b"vscg"], "{name}: {key:?}");
            assert_eq!(photosplice_io::vector_map::fill_from_vscg(&fills[0].data).as_ref(), Some(&edited), "{name}: vscg");
            let back = import(name, &out.bytes).unwrap().document;
            let LayerContent::Shape(s) = &back.layers[at].content else { panic!("{name}: not a shape") };
            assert_eq!(s.fill.as_ref(), Some(&edited), "{name}");
        }
    }
}
