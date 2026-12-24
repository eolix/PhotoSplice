//! #14206: Auto-Blend Layers takes the pixels of a selected group into the blend, next to a
//! selected pixel layer; #14204: it is unavailable with a type layer or a smart object selected.

use super::*;

const W: i32 = 400;
const H: i32 = 300;

/// Six coloured blocks over a noise floor, multiplied by `gain`, written into `id` over x `x0..x1`.
fn paint_scene(s: &mut Session, id: LayerId, x0: i32, x1: i32, gain: f32) {
    s.edit("scene", |doc, _| {
        let surf = doc.layer_mut(id).unwrap().surface_mut().unwrap();
        let blocks: [(Rect, [f32; 3]); 6] = [
            (Rect::new(30, 40, 90, 110), [0.9, 0.1, 0.1]),
            (Rect::new(120, 60, 190, 140), [0.1, 0.8, 0.2]),
            (Rect::new(200, 170, 260, 250), [0.1, 0.2, 0.9]),
            (Rect::new(250, 30, 320, 90), [0.9, 0.8, 0.1]),
            (Rect::new(300, 150, 370, 230), [0.8, 0.2, 0.8]),
            (Rect::new(60, 190, 140, 260), [0.1, 0.8, 0.8]),
        ];
        let mut seed = 7u64;
        for y in 0..H {
            for x in x0..x1 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let noise = ((seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.06;
                let c = blocks.iter().find(|(r, _)| r.contains(x, y)).map_or([0.5; 3], |(_, c)| *c);
                let px = c.map(|v| ((v + noise) * gain).clamp(0.0, 1.0));
                surf.fill_rect(Rect::new(x, y, x + 1, y + 1), &[px[0], px[1], px[2], 1.0]);
            }
        }
        Ok(())
    })
    .unwrap();
}

/// Left (the scene at x 0..240) and Right (the scene at x 160..400, darkened), overlapping at
/// x 160..240, no Background.
fn two_sides() -> (Session, LayerId, LayerId) {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "background": "transparent"})).unwrap();
    s.execute("layer.new.layer", json!({"name": "Left"})).unwrap();
    let left = s.active().unwrap().active_layer.unwrap();
    paint_scene(&mut s, left, 0, 240, 1.0);
    s.execute("layer.new.layer", json!({"name": "Right"})).unwrap();
    let right = s.active().unwrap().active_layer.unwrap();
    paint_scene(&mut s, right, 160, 400, 0.8);
    (s, left, right)
}

fn select(s: &mut Session, ids: &[LayerId]) {
    s.execute("layer.select", json!({"layer": ids[0].0})).unwrap();
    for id in &ids[1..] {
        s.execute("layer.select", json!({"layer": id.0, "mode": "add"})).unwrap();
    }
}

/// Wraps `child` in a new group and returns the group.
fn group_of(s: &mut Session, child: LayerId) -> LayerId {
    select(s, &[child]);
    let r = s.execute("layer.groupLayers", json!({"name": "G"})).unwrap();
    LayerId(r["layer"].as_u64().expect("layer.groupLayers names the new group"))
}

fn layer_count(s: &Session) -> usize {
    s.active().unwrap().doc.walk().len()
}

#[test]
fn a_group_and_a_pixel_layer_blend_together() {
    let (mut s, left, right) = two_sides();
    let group = group_of(&mut s, right);
    select(&mut s, &[left, group]);
    assert!(s.is_enabled("edit.autoBlendLayers"), "a group and a pixel layer selected");
    let before = s.active().unwrap().history.past_len();
    let states = layer_count(&s);
    let r = s.execute("edit.autoBlendLayers", json!({"method": "panorama"})).unwrap();
    let st = s.active().unwrap();
    assert_eq!(st.history.past_len(), before + 1, "one history state");
    let doc = &st.doc;
    let ml = doc.layer(left).unwrap().mask.as_ref().expect("Left gets a mask");
    let mr = doc.layer(right).unwrap().mask.as_ref().expect("Right gets a mask");
    assert!(ml.value(10, H / 2) > 0.9 && mr.value(10, H / 2) < 0.1, "Left keeps its own side");
    assert!(mr.value(390, H / 2) > 0.9 && ml.value(390, H / 2) < 0.1, "the group's layer keeps its side");
    for x in 0..W {
        let (a, b) = (ml.value(x, H / 2), mr.value(x, H / 2));
        assert!((a + b - 1.0).abs() < 0.02, "x {x}: Left {a} + the group {b} is not one layer");
    }
    let g = doc.layer(group).unwrap();
    assert!(g.mask.is_none(), "the group carries no mask");
    assert_eq!(g.children().map_or(0, <[Layer]>::len), 1, "the group still holds one layer");
    // One merged layer, above the group rather than inside it.
    assert_eq!(layer_count(&s), states + 1, "one new layer, the merged one ({r})");
    let blended = LayerId(r["blended"].as_u64().expect("Seamless Tones is on by default"));
    let doc = &s.active().unwrap().doc;
    assert!(doc.layers.iter().any(|l| l.id == blended), "the merged layer sits beside the group");
    s.undo();
    let doc = &s.active().unwrap().doc;
    assert!(doc.layer(left).unwrap().mask.is_none() && doc.layer(right).unwrap().mask.is_none(), "undo removes both masks");
}

/// A group selected together with its own pixel layer lends that layer once.
#[test]
fn a_group_and_its_own_layer_count_once() {
    let (mut s, left, right) = two_sides();
    let group = group_of(&mut s, right);
    select(&mut s, &[left, group, right]);
    let r = s.execute("edit.autoBlendLayers", json!({"method": "panorama"})).unwrap();
    assert_eq!(r["layers"], json!([left.0, right.0]));
}

/// Hidden, masked or clipped groups and a group of two layers lend nothing: Auto-Blend sees one
/// pixel layer and stays unavailable, as before.
#[test]
fn groups_outside_the_measured_case_lend_nothing() {
    type Setup = fn(&mut Session, LayerId, LayerId);
    let cases: [(&str, Setup); 4] = [
        ("hidden", |s, g, _| {
            s.execute("layer.setProps", json!({"layer": g.0, "visible": false})).unwrap();
        }),
        ("hidden child", |s, _, child| {
            s.execute("layer.setProps", json!({"layer": child.0, "visible": false})).unwrap();
        }),
        ("masked", |s, g, _| {
            s.execute("layer.select", json!({"layer": g.0})).unwrap();
            s.execute("layer.layerMask.revealAll", json!({})).unwrap();
        }),
        ("two layers", |s, g, _| {
            s.execute("layer.select", json!({"layer": g.0})).unwrap();
            let child = s.active().unwrap().doc.layer(g).unwrap().children().unwrap()[0].id;
            s.execute("layer.select", json!({"layer": child.0})).unwrap();
            s.execute("layer.new.layer", json!({})).unwrap();
        }),
    ];
    for (name, setup) in cases {
        let (mut s, left, right) = two_sides();
        let group = group_of(&mut s, right);
        setup(&mut s, group, right);
        select(&mut s, &[left, group]);
        assert!(!s.is_enabled("edit.autoBlendLayers"), "{name}");
        assert!(s.execute("edit.autoBlendLayers", json!({"method": "panorama"})).is_err(), "{name}");
    }
}

/// #14204: a type layer or a smart object among the selected layers makes Auto-Blend unavailable,
/// and a run is refused without a History state.
#[test]
fn a_type_layer_or_smart_object_makes_auto_blend_unavailable() {
    let unavailable = |s: &mut Session| {
        assert!(!s.is_enabled("edit.autoBlendLayers"), "the menu item is disabled");
        let (doc, steps) = (s.active().unwrap().doc.clone(), s.active().unwrap().history.past_len());
        let err = s.execute("edit.autoBlendLayers", json!({"method": "panorama"})).unwrap_err().to_string();
        assert!(err.ends_with(BLEND_UNAVAILABLE), "{err}");
        assert!(std::sync::Arc::ptr_eq(&doc, &s.active().unwrap().doc), "document unchanged");
        assert_eq!(s.active().unwrap().history.past_len(), steps, "no history state");
    };
    let (mut s, left, right) = two_sides();
    select(&mut s, &[left, right]);
    assert!(s.is_enabled("edit.autoBlendLayers"), "pixel layers alone still blend");
    let text = LayerId(s.execute("type.create", json!({"x": 2, "y": 20, "text": "I", "size": 12})).unwrap()["layer"].as_u64().unwrap());
    select(&mut s, &[left, right, text]);
    unavailable(&mut s);
    let (mut s, left, right) = two_sides();
    let smart = LayerId(s.execute("layer.smartObjects.convertToSmartObject", json!({"layer": left.0})).unwrap()["layer"].as_u64().unwrap());
    select(&mut s, &[smart, right]);
    unavailable(&mut s);
}
