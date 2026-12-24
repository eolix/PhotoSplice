//! Define Pattern takes no selection or one sharp rectangle, as Reference does, and refuses a
//! fully transparent area with Reference's words.

use photosplice_color::PixelFormat;
use photosplice_raster::Surface;
use serde_json::json;

use super::*;

fn dims(r: &serde_json::Value) -> (u64, u64) {
    (r["info"]["width"].as_u64().unwrap(), r["info"]["height"].as_u64().unwrap())
}

fn new_filled_doc(w: u32, h: u32) -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": w, "height": h, "depth": 8})).unwrap();
    s.execute("edit.fill", json!({"color": "#336699"})).unwrap();
    s
}

#[test]
fn elliptical_feathered_and_multi_part_selections_disable_and_reject_define() {
    let mut s = new_filled_doc(160, 120);
    let before = s.patterns.items.len();
    s.execute("select.rect", json!({"x": 10, "y": 10, "width": 60, "height": 40, "ellipse": true})).unwrap();
    assert!(!s.is_enabled("edit.definePattern"));
    assert!(s.execute("edit.definePattern", json!({})).is_err());
    s.execute("select.rect", json!({"x": 20, "y": 20, "width": 60, "height": 40, "feather": 5})).unwrap();
    assert!(!s.is_enabled("edit.definePattern"));
    assert!(s.execute("edit.definePattern", json!({})).is_err());
    s.execute("select.rect", json!({"x": 10, "y": 10, "width": 20, "height": 20})).unwrap();
    s.execute("select.rect", json!({"x": 65, "y": 45, "width": 20, "height": 20, "mode": "add"})).unwrap();
    assert!(!s.is_enabled("edit.definePattern"));
    assert!(s.execute("edit.definePattern", json!({})).is_err());
    assert_eq!(s.patterns.items.len(), before);
}

#[test]
fn single_sharp_rectangle_and_clipped_selection_and_explicit_rect_succeed() {
    let mut s = new_filled_doc(120, 80);
    assert!(s.is_enabled("edit.definePattern"));
    let whole = s.execute("edit.definePattern", json!({"name": "Whole"})).unwrap();
    assert_eq!(dims(&whole), (120, 80));
    s.execute("select.rect", json!({"x": 60, "y": 30, "width": 50, "height": 45})).unwrap();
    assert!(s.is_enabled("edit.definePattern"));
    let sub = s.execute("edit.definePattern", json!({"name": "Sub"})).unwrap();
    assert_eq!(dims(&sub), (50, 45));
    s.execute("select.rect", json!({"x": 100, "y": 60, "width": 40, "height": 40})).unwrap();
    let clipped = s.execute("edit.definePattern", json!({"name": "Clipped"})).unwrap();
    assert_eq!(dims(&clipped), (20, 20));
    s.execute("select.rect", json!({"x": 10, "y": 10, "width": 40, "height": 30, "ellipse": true})).unwrap();
    let explicit = s.execute("edit.definePattern", json!({"name": "Explicit", "rect": [5, 5, 25, 25]})).unwrap();
    assert_eq!(dims(&explicit), (20, 20));
}

#[test]
fn odd_selection_masks_never_panic() {
    let mut s = new_filled_doc(64, 64);
    std::sync::Arc::make_mut(&mut s.active_mut().unwrap().doc).selection = Some(Surface::new(PixelFormat::GRAY8));
    assert!(!s.is_enabled("edit.definePattern"));
    assert!(s.execute("edit.definePattern", json!({})).is_err());
    let mut one_px = Surface::new(PixelFormat::GRAY8);
    one_px.write_region(Rect::new(10, 10, 11, 11), &[1.0]);
    std::sync::Arc::make_mut(&mut s.active_mut().unwrap().doc).selection = Some(one_px);
    assert!(s.is_enabled("edit.definePattern"));
    let one = s.execute("edit.definePattern", json!({"name": "OnePx"})).unwrap();
    assert_eq!(dims(&one), (1, 1));
}

#[test]
fn a_fully_transparent_area_is_refused_with_references_words() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 40, "height": 30, "background": "transparent"})).unwrap();
    let before = s.patterns.items.len();
    let e = s.execute("edit.definePattern", json!({})).unwrap_err();
    assert!(e.to_string().contains(EMPTY_AREA_ERROR), "{e}");
    assert_eq!(s.patterns.items.len(), before, "nothing is added");
    // One visible pixel is enough.
    s.execute("select.rect", json!({"x": 3, "y": 3, "width": 1, "height": 1})).unwrap();
    s.execute("edit.fill", json!({"color": "#ff0000"})).unwrap();
    s.execute("select.deselect", json!({})).unwrap();
    s.execute("edit.definePattern", json!({})).unwrap();
}
