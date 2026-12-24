//! Edit › Color Settings › Working RGB drives the process-wide working RGB
//! (`photosplice_color::convert::set_working_rgb`) that untagged RGB documents display and convert
//! in, as in Reference (#14224).
//!
//! In its own integration-test binary on purpose (like `working_gray.rs`): changing the working
//! RGB changes how every untagged RGB document shows, which would race the engine's unit tests.
//! One test, so nothing in this binary races it either.

use photosplice_cms::Builtin;
use photosplice_color::convert::working_rgb_profile;
use photosplice_color::{Color, ColorMode, SampleType};
use photosplice_doc::{Document, Size};
use photosplice_engine::Session;
use photosplice_engine::color_cmds::{composite_profile, document_profile, working_profile};
use serde_json::json;

#[test]
fn working_rgb_setting_shows_and_converts_untagged_rgb() {
    let srgb = Builtin::Srgb.profile().content_hash();
    let mut s = Session::new();
    assert_eq!(working_rgb_profile().content_hash(), srgb, "the default is sRGB, in the settings and the process");
    s.add_document(Document::with_background("u", Size::new(4, 4), ColorMode::Rgb, SampleType::U8, Color::rgba(0.2, 0.6, 0.9, 1.0)), None);
    let untagged = s.active().unwrap().doc.clone();
    assert_eq!(s.color.canvas_display(&untagged).unwrap().source.content_hash(), srgb);
    let st = s.active().unwrap();
    let (rev, clean) = (st.revision, st.saved_revision == st.revision);

    // Adobe RGB: the untagged document now shows and converts in it, redraws, and stays as clean
    // and as untagged as it was.
    let r = s.execute("edit.colorSettings", json!({"workingRgb": "adobe-rgb-compat", "intent": "perceptual", "bpc": false})).unwrap();
    assert!(r["working"]["rgb"].as_str().unwrap().starts_with("Adobe RGB"));
    let adobe = Builtin::AdobeRgbCompat.profile().content_hash();
    assert_eq!(working_rgb_profile().content_hash(), adobe);
    assert_eq!(working_profile(ColorMode::Rgb).content_hash(), adobe);
    assert_eq!(working_profile(ColorMode::Indexed).content_hash(), srgb, "Indexed keeps sRGB");
    assert_eq!(document_profile(&untagged).content_hash(), adobe);
    assert_eq!(composite_profile(&untagged).content_hash(), adobe, "the canvas reads it in the working RGB");
    let st = s.active().unwrap();
    assert!(st.revision > rev, "untagged RGB documents redraw");
    assert_eq!(st.saved_revision == st.revision, clean, "and stay as clean as they were");
    assert!(st.doc.icc_profile.is_none(), "and stay untagged");
    assert_eq!(s.color.canvas_display(&untagged).unwrap().source.content_hash(), adobe, "the display cache keys on the working RGB");
    // A tagged document is not affected.
    let mut tagged = (*untagged).clone();
    tagged.icc_profile = Some(Builtin::Srgb.profile().to_bytes());
    assert_eq!(document_profile(&tagged).content_hash(), srgb);
    // The settings travel with the preferences.
    let mut t = Session::new();
    t.load_prefs_json(&s.prefs_to_json()).unwrap();
    assert_eq!(t.color.settings, s.color.settings);

    // A conversion starts from the working RGB: the same numbers convert to other CMYK values.
    let cmyk = |s: &mut Session| {
        s.execute("file.new", json!({"width": 2, "height": 2, "background": "#ff0000"})).unwrap();
        s.execute("image.mode.cmyk", json!({})).unwrap();
        s.active().unwrap().doc.layers[0].surface().unwrap().pixel(0, 0)
    };
    let from_adobe = cmyk(&mut s);

    // The preferences move it too, and resetting brings back sRGB.
    s.execute("prefs.reset", json!({"path": "colorSettings"})).unwrap();
    assert_eq!(working_rgb_profile().content_hash(), srgb);
    let from_srgb = cmyk(&mut s);
    assert!(from_adobe.iter().zip(&from_srgb).any(|(a, b)| (a - b).abs() > 0.02), "{from_adobe:?} vs {from_srgb:?}");
    s.execute("prefs.set", json!({"path": "colorSettings.workingRgb", "value": "display-p3"})).unwrap();
    assert_eq!(working_rgb_profile().content_hash(), Builtin::DisplayP3.profile().content_hash());
    s.execute("prefs.reset", json!({"path": "colorSettings.workingRgb"})).unwrap();
    assert_eq!(working_rgb_profile().content_hash(), srgb);
}
