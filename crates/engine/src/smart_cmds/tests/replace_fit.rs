//! Replace Contents keeps the placed transform, centred on the replaced contents, as Reference does
//! (the numbers mirror the Reference measurement at 0.4×: a 1000 px canvas there, 400 px here).

use super::*;
use photosplice_geom::warp::{Warp, WarpStyle};

fn png(dir: &std::path::Path, name: &str, w: u32, h: u32) -> String {
    let doc = Document::with_background(
        "p",
        Size::new(w, h),
        photosplice_color::ColorMode::Rgb,
        photosplice_color::SampleType::U8,
        photosplice_color::Color::rgba(1.0, 0.0, 0.0, 1.0),
    );
    let path = dir.join(name);
    std::fs::write(&path, photosplice_io::export(&doc, "png", &Default::default()).unwrap().bytes).unwrap();
    path.to_str().unwrap().to_string()
}

/// A 400 × 400 document with `a40.png` placed in its middle (190..210 at 50 %), plus the files.
fn placed(tag: &str) -> (Session, std::path::PathBuf, [String; 3]) {
    let dir = std::env::temp_dir().join(format!("pcraft-replace-fit-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [png(&dir, "a40.png", 40, 40), png(&dir, "c160.png", 160, 160), png(&dir, "b80x30.png", 80, 30)];
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 400, "height": 400})).unwrap();
    s.execute("file.placeEmbedded", json!({"path": files[0], "scale": 100, "smartObject": true})).unwrap();
    assert_eq!(active_smart(&s).transform.m, [1.0, 0.0, 0.0, 1.0, 180.0, 180.0]);
    (s, dir, files)
}

fn replace(s: &mut Session, path: &str) -> Value {
    s.execute("layer.smartObjects.replaceContents", json!({"path": path})).unwrap()
}

/// Where the source box `[0, 0, w, h]` lands: the document box of an axis-aligned placement.
fn frame(s: &Session, w: f64, h: f64) -> [f64; 4] {
    let [a, _, _, d, e, f] = active_smart(s).transform.m;
    [e, f, e + a * w, f + d * h]
}

#[test]
fn replace_contents_keeps_the_scale_and_centre() {
    let (mut s, dir, [a, c, b]) = placed("scale");
    s.execute("edit.transform", json!({"scaleX": 50, "scaleY": 50})).unwrap();
    assert_eq!(frame(&s, 40.0, 40.0), [190.0, 190.0, 210.0, 210.0]);
    // 160 px at 50 %: 80 px, centred on 200 (Reference: 400 px at 50 % → 400..600 of 1000).
    let r = replace(&mut s, &c);
    assert_eq!(r["warnings"], json!([]), "{r}");
    assert_eq!(frame(&s, 160.0, 160.0), [160.0, 160.0, 240.0, 240.0]);
    // 80 × 30 at 50 %: 40 × 15, its top 192.5 snapped to 193 (Reference: 487.5 → 488).
    replace(&mut s, &b);
    assert_eq!(frame(&s, 80.0, 30.0), [180.0, 193.0, 220.0, 208.0]);
    // Back to 40 px: centred on 200.5, so 190.5 → 191 (Reference: 475.5 → 476).
    replace(&mut s, &a);
    assert_eq!(frame(&s, 40.0, 40.0), [190.0, 191.0, 210.0, 211.0]);
    let cache = active_smart(&s).cache.unwrap();
    assert_eq!(cache.content_bounds(), Rect::new(190, 191, 210, 211));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn replace_contents_at_full_size_shows_the_new_file_at_its_size() {
    let (mut s, dir, [a, c, b]) = placed("full");
    replace(&mut s, &c);
    assert_eq!(frame(&s, 160.0, 160.0), [120.0, 120.0, 280.0, 280.0]);
    replace(&mut s, &b);
    assert_eq!(frame(&s, 80.0, 30.0), [160.0, 185.0, 240.0, 215.0]);
    replace(&mut s, &a);
    assert_eq!(active_smart(&s).transform.m, [1.0, 0.0, 0.0, 1.0, 180.0, 180.0], "back where it started");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn replace_contents_keeps_a_rotation_unsnapped() {
    let (mut s, dir, [_, c, _]) = placed("rotate");
    s.execute("edit.transform", json!({"scaleX": 50, "scaleY": 50, "rotate": 30})).unwrap();
    let before = active_smart(&s).transform;
    let centre = |t: &Affine, w: f64| (t.m[0] * w / 2.0 + t.m[2] * w / 2.0 + t.m[4], t.m[1] * w / 2.0 + t.m[3] * w / 2.0 + t.m[5]);
    replace(&mut s, &c);
    let after = active_smart(&s).transform;
    assert!(before.m[..4].iter().zip(&after.m[..4]).all(|(x, y)| (x - y).abs() < 1e-9), "scale and rotation kept: {before:?} → {after:?}");
    let (c0, c1) = (centre(&before, 40.0), centre(&after, 160.0));
    assert!((c0.0 - c1.0).abs() < 1e-6 && (c0.1 - c1.1).abs() < 1e-6, "same centre: {c0:?} {c1:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn replace_contents_rebases_the_warp_on_the_new_contents() {
    let (mut s, dir, [_, c, _]) = placed("warp");
    s.edit("warp", |doc, active| {
        if let LayerContent::Smart(sm) = &mut doc.layer_mut(active.unwrap()).unwrap().content {
            sm.warp = Some(Warp::preset(WarpStyle::Arc, 50.0, [0.0, 0.0, 40.0, 40.0]));
        }
        crate::smart_cmds::refresh(doc, active.unwrap())?;
        Ok(())
    })
    .unwrap();
    let warped = active_smart(&s).cache.unwrap().content_bounds();
    replace(&mut s, &c);
    let sm = active_smart(&s);
    let w = sm.warp.as_ref().unwrap();
    assert_eq!((w.style, w.bend, w.bounds), (WarpStyle::Arc, 50.0, [0.0, 0.0, 160.0, 160.0]));
    // The warped art scales with the contents (Reference: 241 → 964 px wide for 100 → 400 px).
    let now = sm.cache.unwrap().content_bounds();
    let ratio = f64::from(now.width()) / f64::from(warped.width());
    assert!((ratio - 4.0).abs() < 0.1, "{warped:?} → {now:?}");
    std::fs::remove_dir_all(&dir).ok();
}
