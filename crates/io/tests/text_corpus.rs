//! Type layers in the real-file corpus (`corpus/psd`, gitignored; feature `corpus`, fetched by
//! `cargo xtask corpus --all`; a missing corpus fails).
//!
//! For every text layer: the TySh/EngineData model must parse (text, fonts, sizes, colours,
//! runs), the `TySh` must survive a PSD round trip byte-for-byte, and our engine's re-render is
//! compared with Photoshop's cached pixels. The fonts usually differ, so the comparison checks
//! geometry (ink bounds and alpha overlap) and is reported; the assertions are loose.

#[cfg(feature = "corpus")]
use std::path::{Path, PathBuf};

#[cfg(feature = "corpus")]
use photosplice_doc::Layer;
use photosplice_doc::LayerContent;
#[cfg(feature = "corpus")]
use photosplice_geom::Rect;
#[cfg(feature = "corpus")]
use photosplice_raster::Surface;

#[cfg(feature = "corpus")]
fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("psd") || e.eq_ignore_ascii_case("psb")) {
            out.push(p);
        }
    }
}

#[cfg(feature = "corpus")]
fn walk<'a>(layers: &'a [Layer], out: &mut Vec<&'a Layer>) {
    for l in layers {
        out.push(l);
        if let Some(ch) = l.children() {
            walk(ch, out);
        }
    }
}

#[cfg(feature = "corpus")]
fn alpha(s: &Surface, r: Rect) -> Vec<f32> {
    let n = s.channels();
    s.read_region(r).chunks_exact(n).map(|p| p[n - 1]).collect()
}

#[cfg(feature = "corpus")]
#[test]
fn corpus_text_layers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/psd");
    assert!(root.is_dir(), "{} is missing: run `cargo xtask corpus --all`", root.display());
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    let mut engine = photosplice_text::TextEngine::with_system_fonts();
    let (mut n, mut good_geometry) = (0, 0);
    for f in files {
        let bytes = std::fs::read(&f).unwrap();
        if !bytes.windows(4).any(|w| w == b"TySh") {
            continue;
        }
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let Ok(imp) = photosplice_io::import(&name, &bytes) else {
            continue;
        };
        let doc = imp.document;
        // The document's Txt2 (kept verbatim on export) carries what EngineData can't, e.g.
        // optical kerning; re-reads apply it like an import does.
        let txt2 = doc.metadata.psd_global_blocks.iter().find(|b| &b.1 == b"Txt2").and_then(|b| photosplice_text::psd::parse_txt2(&b.2));
        let mut all = Vec::new();
        walk(&doc.layers, &mut all);
        for l in all {
            let LayerContent::Text(t) = &l.content else {
                continue;
            };
            n += 1;
            assert!(t.psd_raw.is_some());
            assert!(!t.runs.is_empty(), "{name}/{}: no style runs parsed", l.name);
            assert_eq!(t.runs.iter().map(|r| r.len).sum::<usize>().min(t.text.len()), t.text.len(), "{name}/{}: runs cover text", l.name);
            let st = &t.runs[0].style;
            assert!(st.size_pt > 0.0 && st.postscript_name.is_some(), "{name}/{}: {st:?}", l.name);
            // Round trip of the model through our own TySh writer.
            let rebuilt = photosplice_text::psd::build_tysh(t, doc.resolution_dpi, None);
            let mut back = photosplice_text::psd::text_layer_from_tysh(&rebuilt, doc.resolution_dpi).unwrap();
            if let Some(txt2) = &txt2 {
                photosplice_text::psd::apply_txt2(&mut back, &rebuilt, txt2);
            }
            assert_eq!(back.text, t.text);
            assert_eq!(back.char_runs(), t.char_runs(), "{name}/{}", l.name);
            assert_eq!(back.paragraph_runs(), t.paragraph_runs(), "{name}/{}", l.name);
            assert_eq!(back.shape, t.shape);

            // Geometry vs Photoshop's pixels.
            let Some(ps) = &t.cache else { continue };
            let ps_rect = ps.content_bounds();
            let (_, ours) = engine.render(t, doc.resolution_dpi, doc.pixel_format());
            let our_rect = ours.surface.content_bounds();
            let u = Rect::new(ps_rect.x0.min(our_rect.x0), ps_rect.y0.min(our_rect.y0), ps_rect.x1.max(our_rect.x1), ps_rect.y1.max(our_rect.y1));
            let (a, b) = (alpha(ps, u), alpha(&ours.surface, u));
            let inter: f32 = a.iter().zip(&b).map(|(x, y)| x.min(*y)).sum();
            let union: f32 = a.iter().zip(&b).map(|(x, y)| x.max(*y)).sum();
            let iou = if union > 0.0 { inter / union } else { 1.0 };
            let h = ps_rect.height().max(1) as f32;
            let dy = ((ps_rect.y0 + ps_rect.y1) - (our_rect.y0 + our_rect.y1)) as f32 / 2.0;
            let dx0 = (ps_rect.x0 - our_rect.x0) as f32;
            let dh = our_rect.height() as f32 / h;
            let ok = dy.abs() <= 0.25 * h && dx0.abs() <= 0.5 * h && (0.6..1.6).contains(&dh);
            good_geometry += usize::from(ok);
            println!(
                "{name:40} {:12} {:24} {:>6.1}pt {:?} ps={:?} ours={:?} iou={iou:.2} dy={dy:+.1} dx0={dx0:+.1} h×{dh:.2} {}",
                l.name,
                st.postscript_name.as_deref().unwrap_or(""),
                st.size_pt,
                t.shape,
                (ps_rect.x0, ps_rect.y0, ps_rect.width(), ps_rect.height()),
                (our_rect.x0, our_rect.y0, our_rect.width(), our_rect.height()),
                if ok { "ok" } else { "GEOMETRY OFF" }
            );
        }
    }
    println!("text layers: {n}, geometry within tolerance: {good_geometry}");
    if n > 0 {
        assert!(good_geometry * 2 >= n, "most text layers should land where Photoshop drew them");
    }
}

/// Unedited text layers are written back byte-for-byte.
#[cfg(feature = "corpus")]
#[test]
fn corpus_tysh_lossless() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/psd/ag-psd/read-write/text/src.psd");
    let bytes = std::fs::read(&root).unwrap_or_else(|e| panic!("{}: {e}: run `cargo xtask corpus --all`", root.display()));
    let doc = photosplice_io::import("src.psd", &bytes).unwrap().document;
    let out = photosplice_io::export(&doc, "out.psd", &Default::default()).unwrap().bytes;
    let find = |b: &[u8]| {
        let i = b.windows(8).position(|w| w == b"8BIMTySh").unwrap();
        let len = u32::from_be_bytes(b[i + 8..i + 12].try_into().unwrap()) as usize;
        b[i + 12..i + 12 + len].to_vec()
    };
    assert_eq!(find(&bytes), find(&out));
}

/// An unedited save of a Photoshop-authored type file writes its `Txt2` back byte-for-byte
/// (#2374: a regenerated `Txt2` made Photoshop refuse the re-saved file).
#[cfg(feature = "corpus")]
#[test]
fn corpus_photoshop_txt2_survives_an_unedited_save() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/photoshop/text");
    assert!(root.is_dir(), "{} is missing: run `cargo xtask corpus --photoshop`", root.display());
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    let txt2 = |doc: &photosplice_doc::Document| doc.metadata.psd_global_blocks.iter().find(|b| &b.1 == b"Txt2").map(|b| b.2.clone());
    let mut checked = 0;
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        let doc = photosplice_io::import(&name, &std::fs::read(f).unwrap()).unwrap().document;
        let Some(before) = txt2(&doc) else { continue };
        let out = photosplice_io::export(&doc, &name, &Default::default()).unwrap().bytes;
        let back = photosplice_io::import(&name, &out).unwrap().document;
        assert!(txt2(&back) == Some(before), "{name}: Txt2 changed on an unedited save");
        checked += 1;
    }
    assert!(checked > 0, "no Photoshop type files with Txt2 in {}", root.display());
    println!("Txt2 kept byte-for-byte in {checked} Photoshop type files");
}

/// A text layer created in Photosplice (no PSD data) exports as an editable type layer and
/// imports back with the same model.
#[test]
fn created_text_layer_roundtrips_through_psd() {
    use photosplice_color::{Color, ColorMode, SampleType};
    use photosplice_doc::text::{CharStyle, ParagraphRun, ParagraphStyle, TextAlign, TextRun, TextShape};
    use photosplice_doc::{Document, Size, TextLayer};
    let mut doc = Document::new("t", Size::new(120, 80), ColorMode::Rgb, SampleType::U8);
    doc.resolution_dpi = 144.0;
    let a = CharStyle { font_family: "Inter".into(), size_pt: 10.0, color: Color::rgb(0.2, 0.4, 0.6), ..Default::default() };
    let b = CharStyle { faux_bold: true, underline: true, tracking: 50.0, leading_pt: Some(14.0), ..a.clone() };
    let mut t = TextLayer {
        text: "Größe\nzwei".into(),
        runs: vec![TextRun { len: 3, style: a }, TextRun { len: 9, style: b }],
        paragraphs: vec![
            ParagraphRun { len: 7, style: ParagraphStyle { align: TextAlign::Center, space_after_pt: 3.0, ..Default::default() } },
            ParagraphRun { len: 5, style: ParagraphStyle { align: TextAlign::JustifyAll, ..Default::default() } },
        ],
        shape: TextShape::Box { x: 0.0, y: 0.0, width: 100.0, height: 60.0 },
        transform: photosplice_geom::Affine::translate(8.0, 6.0),
        ..Default::default()
    };
    t.sync_summary();
    photosplice_text::TextEngine::new().render_layer(&mut t, doc.resolution_dpi, doc.pixel_format());
    doc.layers.push(photosplice_doc::Layer::new("t", LayerContent::Text(t.clone())));
    let out = photosplice_io::export(&doc, "t.psd", &Default::default()).unwrap();
    assert!(!out.warnings.iter().any(|w| w.contains("text layer")), "{:?}", out.warnings);
    let back = photosplice_io::import("t.psd", &out.bytes).unwrap().document;
    let LayerContent::Text(bt) = &back.layers[0].content else { panic!("not text") };
    let strip = |v: Vec<photosplice_doc::text::TextRun>| {
        v.into_iter()
            .map(|mut r| {
                r.style.postscript_name = None;
                // The document `Txt2` says Contextual Alternates are on where the style leaves
                // them to the shaper (which applies them): read back as an explicit `calt`.
                r.style.features.retain(|f| !(f.tag == "calt" && f.value > 0));
                r.style.color.c = r.style.color.c.map(|c| (c * 1000.0).round() / 1000.0);
                r
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(bt.text, t.text);
    assert_eq!(strip(bt.char_runs()), strip(t.char_runs()));
    assert_eq!(bt.paragraph_runs(), t.paragraph_runs());
    assert_eq!(bt.shape, t.shape);
    assert_eq!(bt.transform, t.transform);
    assert!(bt.cache.as_ref().is_some_and(|c| c.content_bounds().width() > 10));
}

/// A type layer added to a document whose `Txt2` an older Reference wrote (named keys only) has
/// the block written again in the current form, and the layer kept as it was keeps its object's
/// layout, carried across: Reference draws it from that as it did, where laying it out again
/// darkens an old file's type (psd-tools text.psd, Reference CS5: 561 pixels → 0 in Reference
/// 2022). A layout that doesn't convert is laid out again.
#[test]
fn an_older_txt2_is_converted_keeping_unedited_layouts() {
    use photosplice_color::{ColorMode, SampleType};
    use photosplice_doc::{Document, Size, TextLayer};
    use photosplice_text::engine_data::{self as ed, Value as E};
    let layer = |text: &str, x: f64| {
        let mut t = TextLayer {
            text: text.into(),
            font_family: "Inter".into(),
            size_pt: 12.0,
            transform: photosplice_geom::Affine::translate(x, 30.0),
            ..Default::default()
        };
        t.sync_summary();
        photosplice_text::TextEngine::new().render_layer(&mut t, 72.0, photosplice_color::PixelFormat::RGBA8);
        photosplice_doc::Layer::new(text, LayerContent::Text(t))
    };
    let mut doc = Document::new("t", Size::new(200, 80), ColorMode::Rgb, SampleType::U8);
    doc.layers.push(layer("Kept", 10.0));
    // Saved and reopened: the layer's `TySh` as a file holds it; then the document's `Txt2`
    // replaced by an older one describing it (one object, its layout one line of glyphs).
    let saved = photosplice_io::export(&doc, "t.psd", &Default::default()).unwrap().bytes;
    let mut doc = photosplice_io::import("t.psd", &saved).unwrap().document;
    let view = "/View << /Frames [ << /Resource 0 >> ] /RenderedData << /RunArray [ << /RunData << /LineCount 1 >> /Length 5 >> ] >> \
        /Strikes [ << /StreamTag /PathSelectGroupCharacter /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 0 \
        /Children [ << /StreamTag /FrameStrike /Frame 0 /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 2 \
        /Children [ << /StreamTag /LineStrike /Baseline 0.0 /SelectionAscent -9.0 /SelectionDescent 3.0 /Transform << /Origin [ 0.0 0.0 ] >> \
        /Bounds [ 0.0 -9.0 0.0 3.0 ] /ChildProcession 1 /Children [ << /StreamTag /GlyphStrike /Bounds [ 0.0 -9.0 24.0 3.0 ] /Glyphs [ 4 5 6 7 ] \
        /GlyphAdjustments << /Data [ << >> ] /RunLengths [ 5 ] >> /EndsInCR true >> ] >> ] >> ] >> ] >>";
    let legacy = format!(
        "/DocumentResources << /FontSet << /Resources [ << /Resource << /StreamTag /CoolTypeFont /Identifier << /Name (Inter-Regular) /Type 1 >> >> >> ] >> >> \
         /DocumentObjects << /TextObjects [ << /Model << /Text (Kept\r) >> {view} >> ] >>"
    );
    let block = |doc: &mut Document, data: Vec<u8>| match doc.metadata.psd_global_blocks.iter_mut().find(|b| &b.1 == b"Txt2") {
        Some(b) => b.2 = std::sync::Arc::new(data),
        None => doc.metadata.psd_global_blocks.push((*b"8BIM", *b"Txt2", std::sync::Arc::new(data))),
    };
    block(&mut doc, legacy.clone().into_bytes());
    let want = photosplice_text::psd::legacy_layout(ed::parse(format!("<< {view} >>").as_bytes()).unwrap().get("View").unwrap()).unwrap();
    // Unedited: the older block is written as it is.
    let txt2_of = |bytes: &[u8]| {
        let file = photosplice_psd::PsdFile::from_bytes(bytes).unwrap();
        photosplice_text::psd::parse_txt2(&file.global_blocks.iter().find(|b| &b.key == b"Txt2").unwrap().data).unwrap()
    };
    let same = photosplice_io::export(&doc, "t.psd", &Default::default()).unwrap().bytes;
    assert!(txt2_of(&same).path(&["DocumentObjects", "TextObjects"]).is_some());
    // A layer added: the current form, the kept object with its layout, the new one laid out
    // afresh.
    let mut added = doc.clone();
    added.layers.push(layer("Added", 100.0));
    let t = txt2_of(&photosplice_io::export(&added, "t.psd", &Default::default()).unwrap().bytes);
    assert!(t.path(&["DocumentObjects"]).is_none());
    let objects = t.path(&["1", "1"]).and_then(E::as_array).unwrap();
    let text = |o: &E| o.path(&["0", "0"]).and_then(E::as_str).unwrap().to_string();
    assert_eq!(objects.iter().map(text).collect::<Vec<_>>(), ["Kept\r", "Added\r"]);
    assert_eq!(objects[0].get("1"), Some(&want));
    assert_ne!(objects[1].get("1"), Some(&want));
    // A layout that doesn't convert (another kind of strike) isn't carried: the kept layer is
    // laid out again too.
    let mut odd = added.clone();
    block(&mut odd, legacy.replace("/StreamTag /FrameStrike", "/StreamTag /PathStrike").into_bytes());
    let t = txt2_of(&photosplice_io::export(&odd, "t.psd", &Default::default()).unwrap().bytes);
    let objects = t.path(&["1", "1"]).and_then(E::as_array).unwrap();
    let has_lines = |o: &E| String::from_utf8_lossy(&ed::write(o.get("1").unwrap())).contains("/L");
    assert!(objects.len() == 2 && !objects.iter().any(has_lines));
    assert!(has_lines(&E::Dict(vec![("1".into(), want.clone())])));
}
