//! Object Selection clicks on uniform, group and empty-area targets (#12863): Reference answers
//! with partly-selected areas (coverage 254) instead of errors or a status message, and a click on
//! a multi-object layer's empty spot stays a plain nothing-found.
//!
//! The document is the one measured in Reference: 800x600 RGB/8, white Background; pixel layer
//! Shapes with a red (220,30,30) rectangle 100,100-300,250, a blue (30,30,220) disc centre 500,175
//! radius 75 and a grey ramp at y 350-450, transparent elsewhere; pixel layer Green on top with a
//! green (30,160,30) disc centre 650,420 radius 60, transparent elsewhere. Object Selection,
//! Object Finder on, Sample All Layers off.

use super::*;

const W: i32 = 800;
const H: i32 = 600;

/// The measured document: Background, Shapes, Green; Green (the newest layer) is active.
fn issue_document() -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Shapes"})).unwrap();
    paint_new_layer(&mut s, |x, y| {
        if (100..300).contains(&x) && (100..250).contains(&y) {
            return [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0];
        }
        let (dx, dy) = (x as f32 + 0.5 - 500.0, y as f32 + 0.5 - 175.0);
        if dx * dx + dy * dy <= 75.0 * 75.0 {
            return [30.0 / 255.0, 30.0 / 255.0, 220.0 / 255.0, 1.0];
        }
        if (100..500).contains(&x) && (350..450).contains(&y) {
            let v = (100 + 5 * ((x - 100) / 40)) as f32 / 255.0;
            return [v, v, v, 1.0];
        }
        [0.0, 0.0, 0.0, 0.0]
    });
    s.execute("layer.new.layer", json!({"name": "Green"})).unwrap();
    paint_new_layer(&mut s, |x, y| {
        let (dx, dy) = (x as f32 + 0.5 - 650.0, y as f32 + 0.5 - 420.0);
        if dx * dx + dy * dy <= 60.0 * 60.0 {
            return [30.0 / 255.0, 160.0 / 255.0, 30.0 / 255.0, 1.0];
        }
        [0.0, 0.0, 0.0, 0.0]
    });
    s
}

/// Writes `px` (straight RGBA) over `rect` of the last layer, which may reach past the canvas.
fn paint_rect(s: &mut Session, rect: Rect, px: impl Fn(i32, i32) -> [f32; 4]) {
    s.edit("paint", |doc, _| {
        let Some(surf) = doc.layers.last_mut().and_then(Layer::surface_mut) else {
            return Err(EngineError::Other("the new layer has no surface".into()));
        };
        let n = surf.channels();
        let mut data = Vec::with_capacity((rect.width() * rect.height()) as usize * n);
        for y in rect.y0..rect.y1 {
            for x in rect.x0..rect.x1 {
                let c = px(x, y);
                if n >= 4 {
                    data.extend_from_slice(&c);
                } else {
                    data.extend_from_slice(&c[..n.min(3)]);
                }
            }
        }
        surf.write_region(rect, &data);
        Ok(())
    })
    .unwrap();
}

fn paint_new_layer(s: &mut Session, px: impl Fn(i32, i32) -> [f32; 4]) {
    paint_rect(s, Rect::new(0, 0, W, H), px);
}

fn select_layer(s: &mut Session, name: &str) {
    let id = s.active().unwrap().doc.layers.iter().find(|l| l.name == name).unwrap().id;
    s.execute("layer.select", json!({"layer": id.0})).unwrap();
}

/// Group Layers wraps the Shapes layer in a plain group, which is then the active layer.
fn group_shapes(s: &mut Session) {
    let id = s.active().unwrap().doc.layers.iter().find(|l| l.name == "Shapes").unwrap().id;
    let group = s.execute("layer.groupLayers", json!({"layer": id.0})).unwrap()["layer"].as_u64().unwrap();
    s.execute("layer.select", json!({"layer": group})).unwrap();
    let d = s.active().unwrap();
    assert_eq!(d.doc.layer(d.active_layer.unwrap()).unwrap().content.kind_name(), "Group");
}

/// The selection's 8-bit coverage at a document pixel.
fn cov8(s: &Session, x: i32, y: i32) -> u8 {
    (s.active().unwrap().doc.selection.as_ref().map_or(0.0, |m| m.sample_channel(x, y, 0)) * 255.0).round() as u8
}

/// `[left, top, right, bottom]` of the selection.
fn bounds(s: &Session) -> [i32; 4] {
    let b = s.active().unwrap().doc.selection.as_ref().unwrap().content_bounds();
    [b.x0, b.y0, b.x1, b.y1]
}

/// Over the whole canvas: (fully selected pixels, partly selected pixels, pixels at exactly 254).
fn select_counts(s: &Session) -> (usize, usize, usize) {
    let sel = s.active().unwrap().doc.selection.clone();
    let (mut full, mut part, mut at_254) = (0, 0, 0);
    for y in 0..H {
        for x in 0..W {
            let v = (sel.as_ref().map_or(0.0, |m| m.sample_channel(x, y, 0)) * 255.0).round() as u8;
            if v == 255 {
                full += 1;
            } else if v > 0 {
                part += 1;
                if v == 254 {
                    at_254 += 1;
                }
            }
        }
    }
    (full, part, at_254)
}

fn steps(s: &Session) -> usize {
    s.active().unwrap().history.past_len()
}

/// Background active (uniform white), a click anywhere: the whole canvas, every pixel partly
/// selected at 254, in one "Object Selection" step.
#[test]
fn background_active_click_selects_the_whole_canvas_at_254() {
    for (x, y) in [(200, 175), (650, 420), (5, 5)] {
        let mut s = issue_document();
        select_layer(&mut s, "Background");
        let before = steps(&s);
        let r = s.execute("select.object", json!({"point": [x, y]})).unwrap();
        assert_eq!(r["changed"], true, "Background click at {x},{y}");
        assert_eq!(bounds(&s), [0, 0, 800, 600], "Background click at {x},{y}");
        assert_eq!(select_counts(&s), (0, 480_000, 480_000), "Background click at {x},{y}");
        assert_eq!(steps(&s), before + 1, "one step for the click at {x},{y}");
        assert_eq!(s.active().unwrap().history.undo_label(), Some("Object Selection"));
    }
}

/// A plain group active (Shapes inside it), Sample All Layers off, a click on red: the same
/// whole-canvas result at 254.
#[test]
fn group_active_click_on_red_selects_the_whole_canvas_at_254() {
    let mut s = issue_document();
    group_shapes(&mut s);
    let before = steps(&s);
    let r = s.execute("select.object", json!({"point": [200, 150]})).unwrap();
    assert_eq!(r["changed"], true);
    assert_eq!(bounds(&s), [0, 0, 800, 600]);
    assert_eq!(select_counts(&s), (0, 480_000, 480_000));
    assert_eq!(steps(&s), before + 1, "one step");
}

/// Green active, a click at 200,175 (transparent on Green): the whole canvas except the green
/// disc, partly selected, in one step.
#[test]
fn green_active_click_on_transparency_selects_the_canvas_except_the_disc() {
    let mut s = issue_document();
    let before = steps(&s);
    let r = s.execute("select.object", json!({"point": [200, 175]})).unwrap();
    assert_eq!(r["changed"], true, "the click answers with an area");
    assert_eq!(bounds(&s), [0, 0, 800, 600]);
    let disc = (0..H)
        .flat_map(|y| (0..W).map(move |x| (x, y)))
        .filter(|(x, y)| {
            let (dx, dy) = (*x as f32 + 0.5 - 650.0, *y as f32 + 0.5 - 420.0);
            dx * dx + dy * dy <= 3600.0
        })
        .count();
    assert_eq!(select_counts(&s), (0, (W * H) as usize - disc, (W * H) as usize - disc), "the canvas minus the disc, all at 254");
    assert_eq!(cov8(&s, 650, 420), 0, "the green disc itself stays unselected");
    assert_eq!(steps(&s), before + 1, "one step");
}

/// Shapes active, a click at 650,420 (transparent on Shapes, which holds several objects):
/// nothing selected, no step.
#[test]
fn shapes_active_click_on_the_disc_position_changes_nothing() {
    let mut s = issue_document();
    select_layer(&mut s, "Shapes");
    let before = steps(&s);
    let r = s.execute("select.object", json!({"point": [650, 420]})).unwrap();
    assert_eq!(r["changed"], false, "a multi-object layer's empty spot finds nothing");
    assert!(s.active().unwrap().doc.selection.is_none());
    assert_eq!(steps(&s), before, "no history step");
}

/// Green active, a click on the green disc: the disc itself, not an area answer.
#[test]
fn green_active_click_on_the_disc_still_selects_only_the_disc() {
    let mut s = issue_document();
    let r = s.execute("select.object", json!({"point": [650, 420]})).unwrap();
    assert_eq!(r["changed"], true);
    assert!(cov8(&s, 650, 420) >= 128, "the disc is selected");
    assert!(cov8(&s, 200, 175) < 128 && cov8(&s, 500, 175) < 128, "nothing else joins it");
}

/// Not measured, so kept: the rectangle path keeps the #5246 error over an empty area, and a
/// point outside the canvas keeps it on a pixel layer.
#[test]
fn rectangles_over_transparency_and_points_off_the_canvas_still_error() {
    let mut s = issue_document();
    let e = s.execute("select.object", json!({"rect": [100, 100, 150, 150]})).unwrap_err().to_string();
    assert!(e.contains("no pixels in that area") && e.contains("sampleAllLayers"), "{e}");
    select_layer(&mut s, "Shapes");
    let e = s.execute("select.object", json!({"point": [820, 300]})).unwrap_err().to_string();
    assert!(e.contains("no pixels in that area"), "{e}");
    assert!(s.active().unwrap().doc.selection.is_none());
}

/// An 800x600 document whose Background is painted flat `color`, Background active.
fn flat_background_document(color: &str) -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("select.all", json!({})).unwrap();
    s.execute("edit.fill", json!({"color": color})).unwrap();
    s.execute("select.deselect", json!({})).unwrap();
    s
}

/// Flatness doesn't depend on a working step: a uniform red Background is as flat as white, and
/// one deviating pixel breaks it.
#[test]
fn a_uniform_red_background_is_flat_and_one_pixel_breaks_it() {
    let mut s = flat_background_document("#dc1e1e");
    let r = s.execute("select.object", json!({"point": [200, 175]})).unwrap();
    assert_eq!(r["changed"], true, "a uniform red fill is as flat as white");
    assert_eq!(select_counts(&s), (0, 480_000, 480_000));
    let mut s = flat_background_document("#dc1e1e");
    s.execute("paint.pencil", json!({"points": [[600, 400]], "size": 2, "color": "#000000"})).unwrap();
    let r = s.execute("select.object", json!({"point": [200, 175]})).unwrap();
    assert_eq!(r["changed"], false, "one dark pixel makes the layer not flat");
    assert!(s.active().unwrap().doc.selection.is_none());
}

/// A solid rectangle on a transparent layer is one object: a click well outside it answers the
/// canvas with the rectangle cut out.
#[test]
fn a_solid_rectangle_on_a_transparent_layer_is_cut_from_the_area_answer() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Card"})).unwrap();
    paint_new_layer(&mut s, |x, y| if (100..300).contains(&x) && (100..250).contains(&y) { [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0] } else { [0.0; 4] });
    let r = s.execute("select.object", json!({"point": [650, 420]})).unwrap();
    assert_eq!(r["changed"], true);
    assert_eq!(bounds(&s), [0, 0, 800, 600]);
    assert_eq!(cov8(&s, 200, 150), 0, "the rectangle stays unselected");
    assert_eq!(select_counts(&s), (0, 480_000 - 200 * 150, 480_000 - 200 * 150));
}

/// A full-height stripe along the canvas edge: the answer's bounds trim to the selected pixels.
#[test]
fn a_full_height_cut_trims_the_area_answer_bounds_to_the_selected_pixels() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Stripe"})).unwrap();
    paint_new_layer(&mut s, |x, _| if x < 100 { [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0] } else { [0.0; 4] });
    let r = s.execute("select.object", json!({"point": [400, 300]})).unwrap();
    assert_eq!(r["changed"], true);
    assert_eq!(bounds(&s), [100, 0, 800, 600]);
    assert_eq!(r["bounds"], json!([100, 0, 700, 600]), "the reported bounds match the selection");
    assert_eq!(select_counts(&s), (0, 480_000 - 100 * 600, 480_000 - 100 * 600));
}

/// A 1 px transparent hole inside a card is a transparent spot: the canvas minus the card.
#[test]
fn a_one_pixel_hole_in_a_card_is_a_transparent_spot_not_the_opaque_part() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Card"})).unwrap();
    paint_new_layer(&mut s, |x, y| {
        if (100..500).contains(&x) && (100..400).contains(&y) && (x, y) != (301, 251) { [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0] } else { [0.0; 4] }
    });
    let r = s.execute("select.object", json!({"point": [301, 251]})).unwrap();
    assert_eq!(r["changed"], true, "the clicked pixel is transparent on the card");
    assert_eq!(cov8(&s, 301, 251), 254, "the hole joins the area answer");
    assert_eq!(cov8(&s, 300, 251), 0, "the card's own pixels stay unselected");
}

/// Smart Object and type targets keep their answer from before #12863: #5246's error over empty
/// canvas, never an area answer.
#[test]
fn a_smart_object_target_takes_no_area_answer_and_keeps_its_no_pixels_error() {
    let mut s = flat_background_document("#ffffff");
    s.execute("layer.new.layer", json!({"name": "Card"})).unwrap();
    paint_new_layer(&mut s, |x, y| if (100..300).contains(&x) && (100..250).contains(&y) { [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0] } else { [0.0; 4] });
    s.execute("layer.smartObjects.convertToSmartObject", json!({})).unwrap();
    let e = s.execute("select.object", json!({"point": [650, 420]})).unwrap_err().to_string();
    assert!(e.contains("no pixels in that area") && e.contains("sampleAllLayers"), "{e}");
    assert!(s.active().unwrap().doc.selection.is_none());
}

/// With the layer mask or a single channel as the edit target, a flat layer's click keeps the
/// plain nothing-found: no selection, no step.
#[test]
fn a_targeted_layer_mask_or_channel_takes_no_area_answer() {
    let mut s = flat_background_document("#dc1e1e");
    s.execute("layer.layerMask.revealAll", json!({})).unwrap();
    for channel in ["mask", "red"] {
        s.execute("channel.target", json!({"channel": channel})).unwrap();
        let before = steps(&s);
        let r = s.execute("select.object", json!({"point": [200, 175]})).unwrap();
        assert_eq!(r["changed"], false, "a {channel} target keeps the nothing-found answer");
        assert!(s.active().unwrap().doc.selection.is_none(), "{channel}");
        assert_eq!(steps(&s), before, "no history step, {channel}");
    }
    s.execute("channel.target", json!({"channel": "composite"})).unwrap();
    let r = s.execute("select.object", json!({"point": [200, 175]})).unwrap();
    assert_eq!(r["changed"], true, "back on the composite the area answer returns");
}

/// Pixels hanging past the canvas edge: no #5246 message where the layer has pixels, and the
/// click there stays the silent nothing-found.
#[test]
fn an_out_of_canvas_point_over_pixels_past_the_edge_promises_no_error() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Overhang"})).unwrap();
    paint_rect(&mut s, Rect::new(W - 10, 100, W + 90, 120), |_, _| [220.0 / 255.0, 30.0 / 255.0, 30.0 / 255.0, 1.0]);
    let d = s.active().unwrap();
    let (doc, layer) = (std::sync::Arc::clone(&d.doc), d.active_layer);
    assert!(!point_reports_sampled_pixels_error(&doc, layer, false, Rect::from_xywh(W + 20, 110, 1, 1)));
    assert!(point_reports_sampled_pixels_error(&doc, layer, false, Rect::from_xywh(W + 200, 110, 1, 1)));
    let r = s.execute("select.object", json!({"point": [W + 20, 110]})).unwrap();
    assert_eq!(r["changed"], false);
    assert!(s.active().unwrap().doc.selection.is_none());
}

/// A remembered object doesn't answer for a transparent hole inside it: the cache reads the
/// clicked pixel first.
#[test]
fn the_object_finder_cache_checks_the_clicked_pixel_before_reusing_an_object() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": 8, "background": "transparent"})).unwrap();
    paint_new_layer(&mut s, |x, y| {
        let first = (110..370).contains(&x) && (110..290).contains(&y) && (x, y) != (242, 217);
        let second = (530..590).contains(&x) && (390..445).contains(&y);
        if first || second { [0.75, 0.1, 0.1, 1.0] } else { [0.0; 4] }
    });
    let r = s.execute("select.object", json!({"point": [241, 217]})).unwrap();
    assert_eq!(r["changed"], true);
    assert_eq!(s.object_finder.len(), 1);
    let d = s.active().unwrap();
    let (doc, target) = (std::sync::Arc::clone(&d.doc), d.active_layer);
    assert!(s.object_finder.lookup(&doc, target, 242.5, 217.5).is_none(), "the hole is transparent");
    assert!(s.object_finder.lookup(&doc, target, 241.5, 217.5).is_some());
}
