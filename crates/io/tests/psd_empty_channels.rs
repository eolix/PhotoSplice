mod common;
use common::Features;
use photosplice_color::{ColorMode, SampleType};
use photosplice_io::{ExportOptions, export};
use photosplice_psd::{Compression, PsdFile};

#[test]
fn empty_layer_and_mask_channels_use_raw_without_a_payload() {
    for mode in [ColorMode::Rgb, ColorMode::Grayscale] {
        for depth in [SampleType::U8, SampleType::U16, SampleType::F32] {
            for ext in ["out.psd", "out.psb"] {
                let mut doc = common::gen_doc(mode, depth, Features::ALL);
                let mut masked = common::raster("Uniform mask", doc.pixel_format(), photosplice_geom::Rect::new(0, 0, 3, 3), 1, true);
                masked.mask = Some(photosplice_doc::LayerMask {
                    surface: photosplice_raster::Surface::new(photosplice_color::PixelFormat::new(ColorMode::Grayscale, depth, false)),
                    enabled: true,
                    linked: true,
                    density: 1.0,
                    feather: 0.0,
                });
                doc.layers.push(masked);
                let bytes = export(&doc, ext, &ExportOptions::default()).unwrap().bytes;
                let file = PsdFile::from_bytes(&bytes).unwrap();
                let mut empty = 0;
                let mut empty_masks = 0;
                for layer in file.layers() {
                    for channel in &layer.channels {
                        let rect = layer.channel_rect(channel.id);
                        if rect.width() == 0 || rect.height() == 0 {
                            empty += 1;
                            if channel.id == -2 {
                                empty_masks += 1;
                            }
                            assert_eq!(channel.compression, Some(Compression::Raw), "{mode:?} {depth:?} {ext}: {} channel {}", layer.name(), channel.id);
                            assert!(channel.data.is_empty());
                        }
                    }
                }
                assert!(empty > 0);
                assert!(empty_masks > 0);
            }
        }
    }
}

/// A user mask flagged as rendered from other data (mask flag bit 3) that is white everywhere is
/// no user mask, as Reference reads it (psd-tools 2layer_8ele_tblocks: its adjustment layer had
/// none, and writing the mask back gave it an empty white one); without the flag it stays.
#[test]
fn a_white_mask_rendered_from_other_data_is_no_user_mask() {
    let mut doc = photosplice_doc::Document::new("m", photosplice_doc::Size::new(4, 4), ColorMode::Rgb, SampleType::U8);
    let mut l = common::raster("masked", doc.pixel_format(), photosplice_geom::Rect::new(0, 0, 3, 3), 1, true);
    l.mask = Some(photosplice_doc::LayerMask {
        surface: photosplice_raster::Surface::with_default(photosplice_color::PixelFormat::new(ColorMode::Grayscale, SampleType::U8, false), &[1.0]),
        enabled: true,
        linked: true,
        density: 1.0,
        feather: 0.0,
    });
    doc.layers.push(l);
    let bytes = export(&doc, "m.psd", &ExportOptions::default()).unwrap().bytes;
    for (flag, kept) in [(0u8, true), (8, false)] {
        let mut file = PsdFile::from_bytes(&bytes).unwrap();
        let rec = file.layers_mut().iter_mut().find(|r| r.name() == "masked").unwrap();
        let photosplice_psd::MaskData::Mask(m) = &mut rec.mask else { panic!("a mask record") };
        assert!(m.rect.is_empty() && m.default_color == 255, "{m:?}");
        m.flags |= flag;
        let back = photosplice_io::import("m.psd", &file.to_bytes().unwrap()).unwrap().document;
        let l = back.layers.iter().find(|l| l.name == "masked").unwrap();
        assert_eq!(l.mask.is_some(), kept, "flag {flag}");
    }
}

/// A layer's and its mask's rectangles as read (Reference keeps a transparent margin, psd-tools
/// 2layers; a mask's whole canvas around a white column, posterize_16bits) are written back while
/// the pixels' bounds are the ones read; a moved layer gets its own bounds.
#[test]
fn layer_and_mask_rectangles_as_read_are_kept() {
    use photosplice_geom::Rect;
    let mut doc = photosplice_doc::Document::new("r", photosplice_doc::Size::new(40, 30), ColorMode::Rgb, SampleType::U8);
    let mut l = common::raster("pixels", doc.pixel_format(), Rect::new(10, 8, 20, 16), 1, true);
    let held = l.surface().unwrap().content_bounds();
    l.psd_rect = Some((Rect::new(2, 3, 30, 25), held));
    let mut mask = photosplice_raster::Surface::with_default(photosplice_color::PixelFormat::new(ColorMode::Grayscale, SampleType::U8, false), &[0.0]);
    mask.fill_rect(Rect::new(5, 0, 10, 30), &[1.0]);
    l.psd_mask_rect = Some((Rect::new(0, 0, 40, 30), mask.content_bounds()));
    l.mask = Some(photosplice_doc::LayerMask { surface: mask, enabled: true, linked: true, density: 1.0, feather: 0.0 });
    doc.layers.push(l);
    let rects = |bytes: &[u8]| {
        let f = PsdFile::from_bytes(bytes).unwrap();
        let r = f.layers().iter().find(|r| r.name() == "pixels").unwrap().clone();
        let m = r.layer_mask().unwrap().rect;
        ((r.rect.left, r.rect.top, r.rect.right, r.rect.bottom), (m.left, m.top, m.right, m.bottom))
    };
    let bytes = export(&doc, "r.psd", &ExportOptions::default()).unwrap().bytes;
    assert_eq!(rects(&bytes), ((2, 3, 30, 25), (0, 0, 40, 30)));
    // Read back and saved again: the same rectangles, the same pixels.
    let back = photosplice_io::import("r.psd", &bytes).unwrap().document;
    let again = export(&back, "r.psd", &ExportOptions::default()).unwrap().bytes;
    assert_eq!(rects(&again), ((2, 3, 30, 25), (0, 0, 40, 30)));
    let (a, b) = (photosplice_compose::flatten(&doc).px, photosplice_compose::flatten(&photosplice_io::import("r.psd", &again).unwrap().document).px);
    assert!(a.iter().zip(&b).all(|(p, q)| (0..4).all(|c| (p[c] - q[c]).abs() < 1e-6)));
    // Moved: its own bounds.
    let mut moved = back.clone();
    let l = moved.layers.iter_mut().find(|l| l.name == "pixels").unwrap();
    let s = l.surface().unwrap().clone();
    let mut shifted = photosplice_raster::Surface::new(s.format());
    let src = s.content_bounds();
    shifted.write_interleaved(Rect::new(src.x0 + 3, src.y0, src.x1 + 3, src.y1), &s.to_interleaved(src));
    *l.surface_mut().unwrap() = shifted;
    assert_eq!(rects(&export(&moved, "r.psd", &ExportOptions::default()).unwrap().bytes).0, (13, 8, 23, 16));
}
