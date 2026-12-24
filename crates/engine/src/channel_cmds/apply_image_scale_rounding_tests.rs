//! Apply Image: Add and Subtract divide by Scale, and Reference truncates that quotient at 8 bit
//! instead of rounding it to the nearest level (#14490). Target document (8-bit RGB): left half
//! 200/100/50, right half 50/150/250. Source document: left half 128, right half 255.

use serde_json::{Value, json};

use crate::Session;

const LEFT: i32 = 1;
const RIGHT: i32 = 4;

fn fill_halves(s: &mut Session, left: &str, right: &str) {
    for (x, color) in [(0, left), (3, right)] {
        s.execute("select.rect", json!({"x": x, "y": 0, "width": 3, "height": 4, "mode": "replace"})).unwrap();
        s.execute("edit.fill", json!({"color": color})).unwrap();
    }
    s.execute("select.deselect", json!({})).unwrap();
}

fn pair(depth: u32, mode: &str, target_left: &str, target_right: &str) -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 6, "height": 4, "depth": depth, "mode": mode})).unwrap();
    fill_halves(&mut s, target_left, target_right);
    s.execute("file.new", json!({"width": 6, "height": 4, "depth": depth, "mode": mode})).unwrap();
    fill_halves(&mut s, "#808080", "#ffffff");
    s.set_active(0);
    s
}

fn levels(s: &Session, x: i32, y: i32) -> [u32; 3] {
    let d = s.active().unwrap();
    let p = d.doc.layer(d.active_layer.unwrap()).unwrap().surface().unwrap().rgba(x, y);
    [0, 1, 2].map(|c| (p[c] * 255.0 + 0.5) as u32)
}

fn apply(s: &mut Session, params: Value) {
    s.execute("image.applyImage", params).unwrap();
}

#[test]
fn add_scale_two_truncates_the_fractional_quotient_and_keeps_whole_ones() {
    let mut s = pair(8, "rgb", "#c86432", "#3296fa");
    apply(&mut s, json!({"source": {"document": 1}, "blending": "add", "scale": 2, "offset": 0}));
    assert_eq!(levels(&s, RIGHT, 1), [152, 202, 252], "(50 + 255) / 2 = 152.5 drops the fraction");
    assert_eq!(levels(&s, LEFT, 1), [164, 114, 89], "a whole quotient never drops a level");
}

#[test]
fn subtract_scale_two_truncates_too() {
    // The target is the base: (255 - 128) / 2 = 63.5 becomes 63.
    let mut s = pair(8, "rgb", "#ffffff", "#ffffff");
    apply(&mut s, json!({"source": {"document": 1}, "blending": "subtract", "scale": 2, "offset": 0}));
    assert_eq!(levels(&s, LEFT, 1), [63, 63, 63]);
    assert_eq!(levels(&s, RIGHT, 1), [0, 0, 0]);
}

#[test]
fn only_the_measured_case_truncates() {
    let rounded = [153, 203, 253];
    // An Offset keeps the rounding.
    let mut s = pair(8, "rgb", "#c86432", "#3296fa");
    apply(&mut s, json!({"source": {"document": 1}, "blending": "add", "scale": 2, "offset": 1}));
    assert_eq!(levels(&s, RIGHT, 1), [154, 204, 254]);
    // A selection keeps the rounding, even a full one.
    let mut s = pair(8, "rgb", "#c86432", "#3296fa");
    s.execute("select.all", json!({})).unwrap();
    apply(&mut s, json!({"source": {"document": 1}, "blending": "add", "scale": 2, "offset": 0}));
    assert_eq!(levels(&s, RIGHT, 1), rounded);
    // 16 bit keeps its precision.
    let mut s = pair(16, "rgb", "#c86432", "#3296fa");
    apply(&mut s, json!({"source": {"document": 1}, "blending": "add", "scale": 2, "offset": 0}));
    assert_eq!(levels(&s, RIGHT, 1), rounded);
}
