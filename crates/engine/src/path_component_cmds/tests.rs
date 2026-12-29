use serde_json::json;

use super::*;

fn session() -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 200, "height": 100})).unwrap();
    s
}

fn square(x: f64, y: f64, side: f64) -> Value {
    json!({"closed": true, "knots": [[x, y], [x + side, y], [x + side, y + side], [x, y + side]]})
}

/// A work path of three squares: 10 px at x 10, 20 px at x 50, 30 px at x 120.
fn three(s: &mut Session) {
    let path = json!({"subpaths": [square(10.0, 10.0, 10.0), square(50.0, 20.0, 20.0), square(120.0, 5.0, 30.0)]});
    s.execute("path.pen", json!({"path": path, "action": "new"})).unwrap();
}

fn boxes(s: &mut Session, p: Value) -> Vec<[f64; 4]> {
    let r = s.execute("path.components.info", p).unwrap();
    r["components"].as_array().unwrap().iter().map(|c| serde_json::from_value(c["bounds"].clone()).unwrap()).collect()
}

fn last_step(s: &Session) -> String {
    s.active().unwrap().history.entries().last().map(|e| e.to_string()).unwrap_or_default()
}

#[test]
fn components_list_move_and_align_left_to_each_other_and_the_canvas() {
    let mut s = session();
    three(&mut s);
    assert_eq!(boxes(&mut s, json!({})), vec![[10.0, 10.0, 10.0, 10.0], [50.0, 20.0, 20.0, 20.0], [120.0, 5.0, 30.0, 30.0]]);
    s.execute("path.components.move", json!({"components": [1], "move": [5, -5]})).unwrap();
    assert_eq!(boxes(&mut s, json!({}))[1], [55.0, 15.0, 20.0, 20.0]);
    assert_eq!(last_step(&s), "Drag Path");
    // Left edges to the left-most selected one.
    s.execute("path.components.align", json!({"components": [1, 2], "align": "left"})).unwrap();
    let b = boxes(&mut s, json!({}));
    assert_eq!((b[0][0], b[1][0], b[2][0]), (10.0, 55.0, 55.0));
    assert_eq!(last_step(&s), "Align Left Edges");
    // Bottoms to the canvas; vertical centres of all three to each other.
    s.execute("path.components.align", json!({"components": [0], "align": "bottom", "to": "canvas"})).unwrap();
    assert_eq!(boxes(&mut s, json!({}))[0][1], 90.0);
    s.execute("path.components.align", json!({"align": "vcenter"})).unwrap();
    let b = boxes(&mut s, json!({}));
    let centre = |b: [f64; 4]| b[1] + b[3] / 2.0;
    assert!((centre(b[0]) - centre(b[1])).abs() < 1e-9 && (centre(b[1]) - centre(b[2])).abs() < 1e-9, "{b:?}");
}

#[test]
fn distribute_widths_leaves_equal_gaps() {
    let mut s = session();
    three(&mut s);
    // Spans 10..150 (140 px) with 60 px of squares: gaps of 40.
    s.execute("path.components.align", json!({"align": "widths"})).unwrap();
    let b = boxes(&mut s, json!({}));
    assert_eq!((b[0][0], b[1][0], b[2][0]), (10.0, 60.0, 120.0));
    assert_eq!(last_step(&s), "Distribute Widths");
    // To each other needs three; two are refused, unchanged.
    assert!(s.execute("path.components.align", json!({"components": [0, 1], "align": "widths"})).is_err());
    assert!(s.execute("path.components.align", json!({"components": [0], "align": "left"})).is_err());
}

#[test]
fn arrange_reorders_components_and_reports_where_they_went() {
    let mut s = session();
    three(&mut s);
    let r = s.execute("path.components.arrange", json!({"components": [0], "order": "front"})).unwrap();
    assert_eq!(r["components"], json!([2]));
    assert_eq!(boxes(&mut s, json!({}))[2], [10.0, 10.0, 10.0, 10.0]);
    assert_eq!(last_step(&s), "Bring Shape To Front");
    let r = s.execute("path.components.arrange", json!({"components": [2], "order": "backward"})).unwrap();
    assert_eq!(r["components"], json!([1]));
    let r = s.execute("path.components.arrange", json!({"components": [1], "order": "back"})).unwrap();
    assert_eq!(r["components"], json!([0]));
    let r = s.execute("path.components.arrange", json!({"components": [0], "order": "forward"})).unwrap();
    assert_eq!(r["components"], json!([1]));
    assert_eq!(boxes(&mut s, json!({}))[1], [10.0, 10.0, 10.0, 10.0]);
    assert_eq!(arranged(4, &[1, 2], "forward"), Some(vec![0, 3, 1, 2]));
    assert_eq!(arranged(4, &[1, 2], "backward"), Some(vec![1, 2, 0, 3]));
}

#[test]
fn set_op_and_shape_layers_and_vector_masks() {
    let mut s = session();
    three(&mut s);
    s.execute("path.components.setOp", json!({"components": [1, 2], "op": "subtract"})).unwrap();
    let r = s.execute("path.components.info", json!({})).unwrap();
    let ops: Vec<&str> = r["components"].as_array().unwrap().iter().map(|c| c["op"].as_str().unwrap()).collect();
    assert_eq!(ops, ["combine", "subtract", "subtract"]);
    assert_eq!(last_step(&s), "Subtract Front Shape");
    // A shape layer: one component moved stops being live; the whole shape moved stays live.
    let id = s.execute("shape.create", json!({"kind": "rect", "rect": [0, 0, 20, 20]})).unwrap()["layer"].as_u64().unwrap();
    s.execute("path.components.move", json!({"name": "layer", "layer": id, "move": [10, 0]})).unwrap();
    assert!(s.execute("shape.info", json!({"layer": id})).unwrap()["live"].is_object());
    assert_eq!(boxes(&mut s, json!({"name": "layer", "layer": id}))[0], [10.0, 0.0, 20.0, 20.0]);
    s.execute("shape.create", json!({"kind": "rect", "rect": [50, 50, 10, 10], "addTo": id})).unwrap();
    s.execute("path.components.align", json!({"name": "layer", "layer": id, "align": "top"})).unwrap();
    assert_eq!(boxes(&mut s, json!({"name": "layer", "layer": id}))[1][1], 0.0);
    // A vector mask.
    let layer = s.execute("layer.new.layer", json!({})).unwrap()["layer"].as_u64().unwrap();
    s.execute("layer.vectorMask.currentPath", json!({"layer": layer})).unwrap();
    s.execute("path.components.move", json!({"name": "layer", "layer": layer, "components": [0], "move": [0, 3]})).unwrap();
    assert_eq!(boxes(&mut s, json!({"name": "layer", "layer": layer}))[0], [10.0, 13.0, 10.0, 10.0]);
}

#[test]
fn bad_params_are_errors_that_leave_the_path_alone() {
    let mut s = session();
    three(&mut s);
    let before = s.active().unwrap().doc.work_path.clone();
    for (cmd, p) in [
        ("path.components.move", json!({"move": [1, 1], "components": [3]})),
        ("path.components.move", json!({"move": [1, 1], "components": []})),
        ("path.components.move", json!({"move": [1, 1], "components": "0"})),
        ("path.components.move", json!({"move": [f64::MAX, 1]})),
        ("path.components.move", json!({})),
        ("path.components.align", json!({"align": "diagonal"})),
        ("path.components.align", json!({"align": "left", "to": "moon"})),
        ("path.components.arrange", json!({"order": "sideways"})),
        ("path.components.setOp", json!({"op": "join"})),
        ("path.components.info", json!({"name": "nope"})),
        ("path.components.move", json!({"name": "layer", "layer": 999, "move": [1, 1]})),
    ] {
        assert!(s.execute(cmd, p.clone()).is_err(), "{cmd} {p}");
    }
    assert_eq!(s.active().unwrap().doc.work_path, before);
}
