//! Reference's painting-only modes on the painting tools: Behind (the Brush, Pencil, Clone Stamp,
//! Pattern Stamp, History Brush, Paint Bucket and Classic gradient) paints beneath the layer's
//! pixels, so only transparency takes paint; Clear (the Paint Bucket here; the Brush's and Pencil's
//! is the erase path) takes the alpha away. Where the target has no transparency (the Background,
//! locked transparency, a mask or channel) Reference greys them, and the commands refuse them
//! without an edit.

use photosplice_geom::Rect;
use serde_json::{Value, json};

use crate::Session;

const W: i32 = 64;
const H: i32 = 48;
const RED: [f32; 4] = [0.8, 0.1, 0.1, 1.0];
const RED_HALF: [f32; 4] = [0.8, 0.1, 0.1, 0.5];
const BLUE: [f32; 4] = [0.1, 0.2, 0.9, 1.0];

/// A 64 × 48 document at `depth` (white Background) with a new active layer above whose pixels
/// are `f`.
fn session(depth: u32, f: impl Fn(i32, i32) -> [f32; 4]) -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "depth": depth, "mode": "rgb", "background": "white"})).unwrap();
    s.execute("layer.new.layer", json!({})).unwrap();
    s.edit("setup", |doc, active| {
        let b = doc.bounds();
        let surf = doc.layer_mut(active.unwrap()).unwrap().surface_mut().unwrap();
        let fmt = surf.format();
        let data: Vec<f32> =
            (b.y0..b.y1).flat_map(|y| (b.x0..b.x1).map(move |x| (x, y))).flat_map(|(x, y)| photosplice_raster::from_rgba(&fmt, f(x, y))).collect();
        surf.write_region(b, &data);
        Ok(())
    })
    .unwrap();
    s
}

/// Opaque red on the left half, transparent on the right.
fn half(x: i32, _: i32) -> [f32; 4] {
    if x < W / 2 { RED } else { [0.0; 4] }
}

/// Blue on the left (a clone source), opaque red next, half-transparent red on the right.
fn mixed(x: i32, _: i32) -> [f32; 4] {
    if x < 32 {
        BLUE
    } else if x < 48 {
        RED
    } else {
        RED_HALF
    }
}

fn rgba(s: &Session, x: i32, y: i32) -> [f32; 4] {
    let st = s.active().unwrap();
    st.doc.layer(st.active_layer.unwrap()).unwrap().surface().unwrap().rgba(x, y)
}

fn layer(s: &Session) -> Vec<f32> {
    let st = s.active().unwrap();
    st.doc.layer(st.active_layer.unwrap()).unwrap().surface().unwrap().read_region(Rect::new(0, 0, W, H))
}

fn steps(s: &Session) -> usize {
    s.active().unwrap().history.past_len()
}

fn close(a: [f32; 4], b: [f32; 4], tol: f32) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol)
}

/// `under` beneath `top` at full coverage: Behind's result.
fn beneath(top: [f32; 4], under: [f32; 4]) -> [f32; 4] {
    let share = under[3] * (1.0 - top[3]);
    let a = top[3] + share;
    let c = |i: usize| (top[i] * top[3] + under[i] * share) / a;
    [c(0), c(1), c(2), a]
}

/// A hard horizontal stroke across the whole layer at y = 24 in blue, with `extra` on top.
fn across(extra: Value) -> Value {
    let mut p = json!({"points": [[4, 24], [60, 24]], "size": 9, "hardness": 1.0, "color": "#1a33e6", "seed": 7});
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    p
}

#[test]
fn brush_and_pencil_behind_paint_only_the_transparency_at_every_depth() {
    for depth in [8, 16, 32] {
        for cmd in ["paint.stroke", "paint.pencil"] {
            let mut s = session(depth, half);
            s.execute(cmd, across(json!({"mode": "behind"}))).unwrap();
            assert!(close(rgba(&s, 16, 24), RED, 0.004), "{depth}-bit {cmd}: the opaque red stays {:?}", rgba(&s, 16, 24));
            let right = rgba(&s, 48, 24);
            assert!(right[3] > 0.99 && right[2] > 0.85, "{depth}-bit {cmd}: the transparency takes the blue {right:?}");
            // Normal over the same layer paints over the red: Behind is what kept it.
            let mut n = session(depth, half);
            n.execute(cmd, across(json!({"mode": "normal"}))).unwrap();
            assert!(rgba(&n, 16, 24)[2] > 0.85, "{depth}-bit {cmd}: Normal paints over the red");
        }
    }
}

#[test]
fn a_stored_behind_brush_paints_behind_and_a_blend_mode_word_ends_it() {
    let mut s = session(8, half);
    s.execute("tools.setBrush", json!({"behind": true})).unwrap();
    assert!(s.tools.brush.behind);
    s.execute("paint.stroke", across(json!({}))).unwrap();
    assert!(close(rgba(&s, 16, 24), RED, 0.004), "stored Behind keeps the red: {:?}", rgba(&s, 16, 24));
    s.execute("paint.stroke", across(json!({"mode": "normal"}))).unwrap();
    assert!(rgba(&s, 16, 24)[2] > 0.85, "a mode word paints Normal: {:?}", rgba(&s, 16, 24));
}

#[test]
fn behind_over_half_transparency_keeps_the_layer_on_top() {
    let mut s = session(16, |_, _| RED_HALF);
    s.execute("paint.stroke", across(json!({"mode": "behind"}))).unwrap();
    let want = beneath(RED_HALF, BLUE);
    assert!(close(rgba(&s, 30, 24), want, 0.01), "{:?} want {want:?}", rgba(&s, 30, 24));
}

/// Every painting tool's Behind (and the bucket's Clear) refuses the Background, a layer with
/// locked transparency and a layer mask, leaving the layer and History as they were.
#[test]
fn painting_modes_are_refused_without_transparency() {
    let tries: Vec<(&str, Value)> = vec![
        ("paint.stroke", across(json!({"mode": "behind"}))),
        ("paint.pencil", across(json!({"mode": "behind"}))),
        ("paint.cloneStamp", json!({"points": [[48, 24]], "size": 9, "source": [16, 24], "mode": "behind"})),
        ("paint.historyBrush", json!({"points": [[48, 24]], "size": 9, "mode": "behind"})),
        ("paint.patternStamp", json!({"points": [[48, 24]], "size": 9, "pattern": "Checkerboard", "mode": "behind"})),
        ("paint.bucket", json!({"x": 48, "y": 24, "mode": "behind"})),
        ("paint.bucket", json!({"x": 48, "y": 24, "mode": "clear"})),
        ("paint.gradient", json!({"from": [0, 0], "to": [64, 0], "mode": "behind"})),
    ];
    for (cmd, p) in &tries {
        // The Background.
        let mut s = Session::new();
        s.execute("file.new", json!({"width": W, "height": H, "background": "white"})).unwrap();
        let (before, past) = (layer(&s), steps(&s));
        assert!(s.execute(cmd, p.clone()).is_err(), "{cmd} {p} on the Background");
        assert_eq!((layer(&s), steps(&s)), (before, past), "{cmd} {p}: the Background changed");
        // Locked transparency.
        let mut s = session(8, half);
        s.execute("layer.setProps", json!({"locks": {"transparency": true}})).unwrap();
        let (before, past) = (layer(&s), steps(&s));
        assert!(s.execute(cmd, p.clone()).is_err(), "{cmd} {p} with locked transparency");
        assert_eq!((layer(&s), steps(&s)), (before, past), "{cmd} {p}: the locked layer changed");
        // A layer mask.
        let mut s = session(8, half);
        s.execute("layer.layerMask.revealAll", json!({})).unwrap();
        let mut masked = p.clone();
        masked["target"] = json!("mask");
        assert!(s.execute(cmd, masked.clone()).is_err(), "{cmd} {masked} on a layer mask");
    }
}

#[test]
fn live_brush_and_clone_strokes_refuse_behind_on_the_background() {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": W, "height": H, "background": "white"})).unwrap();
    assert!(crate::brush_cmds::LiveStroke::begin(&s, &across(json!({"mode": "behind"}))).is_err());
    s.execute("tools.setBrush", json!({"behind": true})).unwrap();
    assert!(crate::brush_cmds::LiveStroke::begin(&s, &across(json!({}))).is_err(), "a stored Behind too");
    let clone = json!({"points": [[48, 24]], "size": 9, "source": [16, 24], "mode": "behind"});
    assert!(crate::retouch_cmds::LiveRetouch::begin(&s, "paint.cloneStamp", &clone).is_err());
}

#[test]
fn clone_stamp_behind_fills_only_the_transparency_and_matches_its_live_stroke() {
    for depth in [8, 16, 32] {
        let mut s = session(depth, |x, y| if x < 32 { BLUE } else { half(x, y) });
        let p = json!({"points": [[40, 24], [60, 24]], "size": 9, "hardness": 100, "source": [8, 24], "mode": "behind"});
        let live = crate::retouch_cmds::LiveRetouch::begin(&s, "paint.cloneStamp", &p).unwrap();
        let live_px = live.doc.layer(s.active().unwrap().active_layer.unwrap()).unwrap().surface().unwrap().read_region(Rect::new(0, 0, W, H));
        s.execute("paint.cloneStamp", p).unwrap();
        // The right half was empty.
        assert!(close(rgba(&s, 50, 24), BLUE, 0.004), "{depth}-bit: the transparency takes the source {:?}", rgba(&s, 50, 24));
        assert_eq!(layer(&s), live_px, "{depth}-bit: the live stroke shows what the commit paints");
        // Over opaque pixels nothing changes.
        let mut o = session(depth, mixed);
        let before = rgba(&o, 40, 24);
        o.execute("paint.cloneStamp", json!({"points": [[40, 24]], "size": 9, "hardness": 100, "source": [8, 24], "mode": "behind"})).unwrap();
        assert_eq!(rgba(&o, 40, 24), before, "{depth}-bit: an opaque pixel keeps its colour");
        // A half-transparent one keeps its paint on top.
        o.execute("paint.cloneStamp", json!({"points": [[56, 24]], "size": 9, "hardness": 100, "source": [8, 24], "mode": "behind"})).unwrap();
        assert!(close(rgba(&o, 56, 24), beneath(RED_HALF, BLUE), 0.01), "{depth}-bit: {:?}", rgba(&o, 56, 24));
    }
}

#[test]
fn healing_brush_has_no_behind() {
    let mut s = session(8, mixed);
    assert!(s.execute("paint.healingBrush", json!({"points": [[48, 24]], "size": 9, "source": [8, 24], "mode": "behind"})).is_err());
}

#[test]
fn pattern_stamp_behind_leaves_opaque_pixels_and_fills_transparency() {
    for depth in [8, 16, 32] {
        let mut s = session(depth, half);
        let p = json!({"points": [[16, 24], [48, 24]], "size": 9, "hardness": 100, "pattern": "Checkerboard", "mode": "behind"});
        s.execute("paint.patternStamp", p).unwrap();
        assert!(close(rgba(&s, 16, 24), RED, 0.004), "{depth}-bit: {:?}", rgba(&s, 16, 24));
        let right = rgba(&s, 48, 24);
        assert!(right[3] > 0.99 && right[0] > 0.75 && right[1] > 0.75, "{depth}-bit: the pattern fills the transparency {right:?}");
    }
}

#[test]
fn history_brush_behind_restores_only_into_transparency() {
    for depth in [8, 16, 32] {
        let mut s = session(depth, |_, _| RED);
        let red_state = steps(&s);
        // Blue over the left half, then the right half emptied.
        s.execute("select.rect", json!({"x": 0, "y": 0, "width": 32, "height": H})).unwrap();
        s.execute("edit.fill", json!({"contents": "color", "color": "#1a33e6"})).unwrap();
        s.execute("select.rect", json!({"x": 32, "y": 0, "width": 32, "height": H})).unwrap();
        s.execute("edit.fill", json!({"contents": "color", "color": "#000000", "mode": "clear"})).unwrap();
        s.execute("select.deselect", json!({})).unwrap();
        s.execute("paint.historyBrush", json!({"points": [[4, 24], [60, 24]], "size": 9, "hardness": 100, "state": red_state, "mode": "behind"})).unwrap();
        assert!(rgba(&s, 16, 24)[2] > 0.85, "{depth}-bit: the opaque blue stays {:?}", rgba(&s, 16, 24));
        assert!(close(rgba(&s, 48, 24), RED, 0.004), "{depth}-bit: the emptied half takes the red back {:?}", rgba(&s, 48, 24));
    }
}

#[test]
fn bucket_behind_and_clear_at_every_depth() {
    for depth in [8, 16, 32] {
        // Behind on the opaque half changes nothing; on the transparent half it fills like Normal.
        let mut s = session(depth, half);
        let left = |s: &Session| (0..H).flat_map(|y| (0..W / 2).map(move |x| (x, y))).map(|(x, y)| rgba(s, x, y)).collect::<Vec<_>>();
        let before = left(&s);
        s.execute("paint.bucket", json!({"x": 16, "y": 24, "color": "#00ff00", "mode": "behind"})).unwrap();
        assert_eq!(left(&s), before, "{depth}-bit: Behind on opaque pixels");
        // Past the anti-aliased rim the transparency stays empty.
        assert_eq!(rgba(&s, 40, 24)[3], 0.0, "{depth}-bit");
        let mut s = session(depth, half);
        s.execute("paint.bucket", json!({"x": 48, "y": 24, "color": "#00ff00", "mode": "behind"})).unwrap();
        let mut n = session(depth, half);
        n.execute("paint.bucket", json!({"x": 48, "y": 24, "color": "#00ff00"})).unwrap();
        assert_eq!(rgba(&s, 48, 24), rgba(&n, 48, 24), "{depth}-bit: Behind over transparency fills as Normal");
        assert!(close(rgba(&s, 16, 24), RED, 0.004), "{depth}-bit: and leaves the opaque half");
        // Clear erases what it fills, half at 50 %.
        let mut c = session(depth, half);
        c.execute("paint.bucket", json!({"x": 16, "y": 24, "mode": "clear", "opacity": 50})).unwrap();
        assert!((rgba(&c, 16, 24)[3] - 0.5).abs() < 0.01, "{depth}-bit: {:?}", rgba(&c, 16, 24));
        c.execute("paint.bucket", json!({"x": 16, "y": 24, "mode": "clear"})).unwrap();
        assert!(rgba(&c, 16, 24)[3] < 0.004, "{depth}-bit: {:?}", rgba(&c, 16, 24));
        assert_eq!(rgba(&c, 48, 24)[3], 0.0);
    }
}

#[test]
fn bucket_takes_the_blend_modes_and_refuses_unknown_words() {
    let mut s = session(8, |_, _| [0.5, 0.5, 0.5, 1.0]);
    s.execute("paint.bucket", json!({"x": 10, "y": 10, "color": "#808080", "mode": "multiply"})).unwrap();
    assert!((rgba(&s, 10, 10)[0] - 0.25).abs() < 0.01, "Multiply darkens: {:?}", rgba(&s, 10, 10));
    for bad in [json!("passThrough"), json!("sideways"), json!(7)] {
        assert!(s.execute("paint.bucket", json!({"x": 10, "y": 10, "mode": bad})).is_err(), "{bad}");
    }
}

#[test]
fn classic_gradient_behind_paints_only_the_transparency() {
    for depth in [8, 16, 32] {
        let mut s = session(depth, half);
        s.execute("paint.gradient", json!({"from": [0, 0], "to": [64, 0], "colors": ["#00ff00", "#00ff00"], "mode": "behind", "dither": false})).unwrap();
        assert!(close(rgba(&s, 16, 24), RED, 0.004), "{depth}-bit: {:?}", rgba(&s, 16, 24));
        assert!(close(rgba(&s, 48, 24), [0.0, 1.0, 0.0, 1.0], 0.004), "{depth}-bit: {:?}", rgba(&s, 48, 24));
    }
}
