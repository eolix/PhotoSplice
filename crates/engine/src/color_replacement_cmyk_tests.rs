//! #11918: in a CMYK/8 document the Color mode of Color Replacement blends on the document's own
//! ink channels, the non-separable rule of ISO 32000-1 11.3.5.3 (C, M and Y complemented, blended
//! like RGB with SetLum / ClipColor, complemented back, K from the backdrop). The four clicks of the
//! issue's table were measured in Reference; with the backdrop and the foreground given as inks the
//! rule lands on them without depending on any CMYK profile.

use photosplice_color::BlendMode;
use photosplice_color::blend::{blend_rgb, lum};
use photosplice_color::convert::{rgb_to_cmyk, with_cmyk_space};
use serde_json::json;

use crate::Session;

/// The four rows of the issue's table: where to click and the inks Reference stored there.
const REFERENCE_ROWS: [(i32, i32, [f32; 4]); 4] = [
    (40, 30, [0.89, 0.71, 0.0, 0.01]), // the red stripe
    (120, 30, [0.42, 0.34, 0.0, 0.0]), // the green stripe
    (280, 30, [0.55, 0.44, 0.0, 0.0]), // the pink stripe
    (40, 90, [0.91, 0.72, 0.0, 0.04]), // block 0
];

/// The backdrop inks Reference measured for those four pixels, in the same order.
const REFERENCE_BACKDROPS: [[f32; 4]; 4] =
    [[0.047_1, 0.968_6, 0.933_3, 0.007_8], [0.749, 0.0, 0.949, 0.0], [0.0, 0.651, 0.427_5, 0.0], [0.145_1, 0.949, 0.878_4, 0.043_1]];

/// Pure blue as Reference's foreground, in the inks it picked.
const REFERENCE_FG: [f32; 4] = [0.933_3, 0.746, 0.0, 0.0];

/// Fill a rectangle with the ink values `inks` as they stand in the document (a colour picked as
/// CMYK fills a CMYK document with exactly those inks). `stand_in` is the sRGB colour the pick
/// belongs to, so different picks don't overwrite each other.
fn fill_inks(s: &mut Session, x: i64, y: i64, w: i64, h: i64, inks: [f32; 4], stand_in: &str) {
    s.execute("tools.setColors", json!({"foreground": stand_in, "foregroundCmyk": inks})).unwrap();
    s.execute("select.rect", json!({"x": x, "y": y, "width": w, "height": h})).unwrap();
    s.execute("edit.fill", json!({"color": stand_in})).unwrap();
    s.execute("select.deselect", json!({})).unwrap();
}

fn fill(s: &mut Session, x: i64, y: i64, w: i64, h: i64, color: &str) {
    s.execute("select.rect", json!({"x": x, "y": y, "width": w, "height": h})).unwrap();
    s.execute("edit.fill", json!({"color": color})).unwrap();
    s.execute("select.deselect", json!({})).unwrap();
}

fn inks(s: &Session, x: i32, y: i32) -> [f32; 4] {
    let st = s.active().unwrap();
    let px = st.doc.layer(st.active_layer.unwrap()).unwrap().surface().unwrap().pixel(x, y);
    std::array::from_fn(|i| px.get(i).copied().unwrap_or(0.0))
}

/// A 40 px hard round tip, default options: one click.
fn click(s: &mut Session, x: i32, y: i32, mode: &str) {
    s.execute("paint.colorReplacement", json!({"points": [[x, y]], "size": 40, "hardness": 100, "mode": mode})).unwrap();
}

/// The ink-channel rule of ISO 32000-1 11.3.5.3 for Color.
fn ink_rule_on(backdrop: [f32; 4], fg: [f32; 4]) -> [f32; 4] {
    let cb = [1.0 - backdrop[0], 1.0 - backdrop[1], 1.0 - backdrop[2]];
    let cs = [1.0 - fg[0], 1.0 - fg[1], 1.0 - fg[2]];
    let r = blend_rgb(BlendMode::Color, cb, cs);
    [1.0 - r[0], 1.0 - r[1], 1.0 - r[2], backdrop[3]]
}

/// The luminosity the rule keeps: that of the C, M and Y channels complemented.
fn ink_lum(v: [f32; 4]) -> f32 {
    lum([1.0 - v[0], 1.0 - v[1], 1.0 - v[2]])
}

fn assert_close_inks(what: &str, got: &[f32; 4], want: &[f32; 4]) {
    for i in 0..4 {
        assert!((got[i] - want[i]).abs() <= 0.5 / 255.0 + 1e-4, "{what}: ink {i} is {:?}, want {want:?}", (got[i] * 255.0).round());
    }
}

/// The backdrop holds the issue's ink values and the foreground was picked as C93.33 M74.60 Y0 K0,
/// so the four clicks measure the rule in the ink channels alone: each lands on Reference's table
/// within 3 percentage points per ink, and on the rule exactly.
#[test]
fn the_color_blend_follows_the_ink_rule_without_a_profile() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 320, "height": 120, "depth": 8, "background": "transparent"})).unwrap();
    s.execute("image.mode.cmyk", json!({})).unwrap();
    for (i, ((x, y, _), backdrop)) in REFERENCE_ROWS.iter().zip(REFERENCE_BACKDROPS).enumerate() {
        let stand_in = format!("#{:06x}", 0x10_00_00 + 0x20_00 * i);
        fill_inks(&mut s, (x - 30) as i64, (y - 30) as i64, 60, 60, backdrop, &stand_in);
    }
    s.execute("tools.setColors", json!({"foreground": "#0000ff", "foregroundCmyk": REFERENCE_FG})).unwrap();
    for (i, (x, y, want)) in REFERENCE_ROWS.into_iter().enumerate() {
        assert_close_inks(&format!("backdrop {i}"), &inks(&s, x, y), &REFERENCE_BACKDROPS[i]);
        click(&mut s, x, y, "color");
        let got = inks(&s, x, y);
        for c in 0..4 {
            assert!((got[c] - want[c]).abs() <= 0.03, "click at ({x}, {y}): ink {c} is {:.2} %, Reference {:.2} %", got[c] * 100.0, want[c] * 100.0);
        }
        assert_close_inks(&format!("the rule for {i}"), &got, &ink_rule_on(REFERENCE_BACKDROPS[i], REFERENCE_FG));
    }
}

/// A Color click keeps the lightness of the pixel it lands on instead of darkening it to the
/// foreground's.
#[test]
fn the_color_click_keeps_the_pixel_s_lightness() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 320, "height": 120, "depth": 8, "background": "transparent"})).unwrap();
    fill(&mut s, 0, 0, 80, 60, "#dc1e1e");
    fill(&mut s, 80, 0, 80, 60, "#1eb43c");
    fill(&mut s, 240, 0, 80, 60, "#f07878");
    fill(&mut s, 0, 60, 80, 60, "#c82828");
    s.execute("image.mode.cmyk", json!({})).unwrap();
    s.execute("tools.setColors", json!({"foreground": [0.0, 0.0, 1.0, 1.0]})).unwrap();
    let fg_lum = ink_lum(with_cmyk_space(None, || rgb_to_cmyk([0.0, 0.0, 1.0])));
    for (x, y, _) in REFERENCE_ROWS {
        let before = inks(&s, x, y);
        assert!((fg_lum - ink_lum(before)).abs() > 0.08, "the fixture does not separate the two lightnesses at ({x}, {y})");
        click(&mut s, x, y, "color");
        let after = inks(&s, x, y);
        assert!((ink_lum(after) - ink_lum(before)).abs() < 0.01, "click at ({x}, {y}): lightness {:.3} -> {:.3}", ink_lum(before), ink_lum(after));
        assert_eq!(after[3], before[3], "K comes from the backdrop");
    }
}
