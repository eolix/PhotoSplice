//! The PSD thumbnail (1036) of an untagged RGB document is converted to sRGB from the working RGB,
//! the space the canvas shows it in, as Reference writes it; a tagged document keeps its own
//! profile and Indexed keeps sRGB.
//!
//! In its own integration-test binary on purpose: the working RGB is process-wide, so changing it
//! would race the other thumbnail tests. One test, so nothing in this binary races it either.

use photosplice_cms::Builtin;
use photosplice_color::{ColorMode, SampleType};
use photosplice_doc::{Document, Layer};
use photosplice_geom::Size;
use photosplice_io::{ExportOptions, export};
use photosplice_psd::PsdFile;
use photosplice_psd::resources::ids;

fn gray_doc() -> Document {
    let mut d = Document::new("thumb", Size::new(40, 40), ColorMode::Rgb, SampleType::U16);
    let fmt = d.pixel_format();
    let mut px = vec![0.0; fmt.channels()];
    photosplice_raster::from_rgba_into(&fmt, [0.5, 0.5, 0.5, 1.0], &mut px);
    let mut layer = Layer::raster("pixels", fmt);
    layer.surface_mut().unwrap().fill_rect(photosplice_geom::Rect::new(0, 0, 40, 40), &px);
    d.layers.push(layer);
    d
}

/// The middle pixel of the saved file's thumbnail.
fn thumb_mid(d: &Document) -> [f32; 3] {
    let out = export(d, "x.psd", &ExportOptions::default()).unwrap();
    let file = PsdFile::from_bytes(&out.bytes).unwrap();
    let r = file.resource(ids::THUMBNAIL).expect("thumbnail");
    let img = photosplice_codecs::decode(&r.data[28..]).unwrap();
    let (w, h) = img.dimensions();
    let px = img.to_normalized();
    let i = ((h / 2 * w + w / 2) * 3) as usize;
    [px[i], px[i + 1], px[i + 2]]
}

fn near(a: [f32; 3], v: f32, tol: f32) -> bool {
    a.iter().all(|x| (x - v).abs() <= tol)
}

#[test]
fn untagged_rgb_thumbnail_follows_the_working_rgb() {
    let d = gray_doc();
    let before = thumb_mid(&d);
    assert!(near(before, 0.5, 0.03), "sRGB working space: the numbers as stored, {before:?}");

    // Linear sRGB as the working RGB: mid gray shows (and previews) as sRGB ≈ 0.735.
    photosplice_color::convert::set_working_rgb(Some(std::sync::Arc::new(Builtin::LinearSrgb.profile().clone())));
    let untagged = thumb_mid(&d);
    let mut tagged = d.clone();
    tagged.icc_profile = Some(std::sync::Arc::new(Builtin::Srgb.profile().to_bytes().to_vec()));
    let own = thumb_mid(&tagged);
    photosplice_color::convert::set_working_rgb(None);

    assert!(near(untagged, 0.735, 0.03), "untagged follows the working RGB: {untagged:?}");
    assert!(near(own, 0.5, 0.03), "a tagged document keeps its own profile: {own:?}");
    assert!(near(thumb_mid(&d), 0.5, 0.03), "back to sRGB");
}
