//! #790: paths can be reshaped after they're drawn, as in Photoshop: the Direct Selection tool
//! (A), and the Pen with ⌘/Ctrl (Direct Selection) or ⌥/Alt (Convert Point). #3204: Convert Point
//! is a tool of its own, in the Pen's flyout.

use egui::Modifiers;
use photosplice_doc::vector::Path;
use photosplice_geom::Point;
use serde_json::json;

use super::{Drag, PathRef};
use crate::PhotospliceApp;
use crate::canvas::{ToolEvent, tool_event};
use crate::state::Tool;

fn app(tool: Tool) -> PhotospliceApp {
    let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
    app.session.execute("file.new", json!({"width": 200, "height": 200})).unwrap();
    app.sync_views();
    app.ui.tool = tool;
    app
}

/// A square work path; knot 1 at (120, 40) is smooth with horizontal handles.
fn with_path(app: &mut PhotospliceApp) {
    let path = json!({"subpaths": [{"closed": true, "knots": [
        [40, 40],
        {"anchor": [120, 40], "in": [100, 40], "out": [140, 40], "smooth": true},
        [120, 120],
        [40, 120],
    ]}]});
    app.run("path.set", json!({"name": "work", "path": path})).unwrap();
}

fn work(app: &PhotospliceApp) -> Path {
    app.session.active().unwrap().doc.work_path.clone().unwrap()
}

fn anchor(app: &PhotospliceApp, k: usize) -> Point {
    work(app).subpaths[0].knots[k].anchor
}

fn steps(app: &PhotospliceApp) -> usize {
    app.session.active().unwrap().history.entries().len()
}

fn drag(app: &mut PhotospliceApp, from: [f64; 2], to: [f64; 2], mods: Modifiers) {
    tool_event(app, ToolEvent::Down { x: from[0], y: from[1], pressure: 1.0 }, mods);
    let mid = [(from[0] + to[0]) / 2.0, (from[1] + to[1]) / 2.0];
    tool_event(app, ToolEvent::Move { x: mid[0], y: mid[1], pressure: 1.0 }, mods);
    tool_event(app, ToolEvent::Move { x: to[0], y: to[1], pressure: 1.0 }, mods);
    tool_event(app, ToolEvent::Up { x: to[0], y: to[1] }, mods);
}

fn click(app: &mut PhotospliceApp, at: [f64; 2], mods: Modifiers) {
    drag(app, at, at, mods);
}

#[test]
fn dragging_an_anchor_moves_it_in_one_undoable_step() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    let (before, n) = (work(&app), steps(&app));
    drag(&mut app, [40.5, 120.5], [50.5, 130.5], Modifiers::NONE);
    assert_eq!(anchor(&app, 3), Point::new(50.0, 130.0));
    assert_eq!(anchor(&app, 0), Point::new(40.0, 40.0), "only the dragged anchor moved");
    assert_eq!(steps(&app), n + 1, "one history step for the whole drag");
    assert_eq!((app.ui.direct_selection.target.clone(), app.ui.direct_selection.anchors.clone()), (Some(PathRef::Work), vec![[0, 3]]));
    assert!(app.session.undo());
    assert_eq!(work(&app), before);
}

#[test]
fn the_preview_is_what_the_drag_commits() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    tool_event(&mut app, ToolEvent::Down { x: 80.0, y: 120.0, pressure: 1.0 }, Modifiers::NONE);
    tool_event(&mut app, ToolEvent::Move { x: 80.0, y: 150.0, pressure: 1.0 }, Modifiers::NONE);
    let Some(Drag::Edit { preview: Some(shown), .. }) = app.ui.direct_selection.drag.clone() else { panic!("a segment drag with a preview") };
    assert_ne!(shown, work(&app), "the document changes only on release");
    tool_event(&mut app, ToolEvent::Up { x: 80.0, y: 150.0 }, Modifiers::NONE);
    assert_eq!(work(&app), shown);
    // The straight bottom segment moved with both its anchors.
    assert_eq!((anchor(&app, 2), anchor(&app, 3)), (Point::new(120.0, 150.0), Point::new(40.0, 150.0)));
}

#[test]
fn a_smooth_points_handles_turn_together_and_alt_breaks_them() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    click(&mut app, [120.0, 40.0], Modifiers::NONE);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 1]], "a click selects the anchor and shows its handles");
    drag(&mut app, [140.0, 40.0], [120.0, 60.0], Modifiers::NONE);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!(k.out_ctrl, Point::new(120.0, 60.0));
    assert!((k.in_ctrl.x - 120.0).abs() < 1e-9 && (k.in_ctrl.y - 20.0).abs() < 1e-9, "the opposite handle turned with it: {:?}", k.in_ctrl);
    drag(&mut app, [120.0, 20.0], [100.0, 20.0], Modifiers::ALT);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!((k.in_ctrl, k.out_ctrl, k.smooth), (Point::new(100.0, 20.0), Point::new(120.0, 60.0), false));
}

#[test]
fn marquee_shift_and_empty_clicks_select_like_photoshop() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    drag(&mut app, [100.0, 100.0], [180.0, 180.0], Modifiers::NONE);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 2]]);
    click(&mut app, [40.0, 120.0], Modifiers::SHIFT);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 2], [0, 3]], "⇧-click adds");
    // Dragging one selected anchor moves them all.
    drag(&mut app, [40.0, 120.0], [40.0, 110.0], Modifiers::NONE);
    assert_eq!((anchor(&app, 2), anchor(&app, 3)), (Point::new(120.0, 110.0), Point::new(40.0, 110.0)));
    click(&mut app, [40.0, 110.0], Modifiers::SHIFT);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 2]], "⇧-click on a selected anchor deselects it");
    click(&mut app, [80.0, 80.0], Modifiers::NONE);
    assert!(app.ui.direct_selection.anchors.is_empty(), "a click on empty canvas deselects");
    click(&mut app, [80.0, 40.0], Modifiers::ALT);
    assert_eq!(app.ui.direct_selection.anchors.len(), 4, "⌥-click selects the whole subpath");
}

#[test]
fn pen_with_command_edits_paths_and_ends_the_one_being_drawn() {
    let mut app = app(Tool::Pen);
    for p in [[30.0, 30.0], [90.0, 30.0]] {
        click(&mut app, p, Modifiers::NONE);
    }
    assert!(app.ui.pen.drawing());
    assert_eq!(work(&app).subpaths[0].knots.len(), 2, "drawn on the work path as it goes");
    // ⌘-drag (Ctrl-drag off the Mac) on the second anchor: the path is finished and edited.
    drag(&mut app, [90.0, 30.0], [90.0, 70.0], Modifiers::COMMAND);
    assert!(!app.ui.pen.drawing());
    assert_eq!(app.ui.tool, Tool::Pen, "the Pen stays the tool");
    let wp = work(&app);
    assert_eq!((wp.subpaths[0].closed, wp.subpaths[0].knots[1].anchor), (false, Point::new(90.0, 70.0)));
    // Without ⌘ the Pen draws again: a new subpath.
    click(&mut app, [150.0, 150.0], Modifiers::NONE);
    assert!(app.ui.pen.drawing());
    assert_eq!(work(&app).subpaths.last().map(|s| s.knots.len()), Some(1));
}

#[test]
fn pen_with_alt_converts_points() {
    let mut app = app(Tool::Pen);
    with_path(&mut app);
    click(&mut app, [120.0, 40.0], Modifiers::ALT);
    assert_eq!(work(&app).subpaths[0].knots[1], photosplice_doc::Knot::corner(120.0, 40.0), "⌥-click makes a corner");
    drag(&mut app, [40.0, 120.0], [40.0, 140.0], Modifiers::ALT);
    let k = work(&app).subpaths[0].knots[3];
    assert_eq!((k.in_ctrl, k.out_ctrl, k.smooth), (Point::new(40.0, 100.0), Point::new(40.0, 140.0), true), "⌥-drag pulls out smooth handles");
    assert!(!app.ui.pen.drawing(), "no pen path was started");
    // ⌥ off the path is a plain Pen click.
    click(&mut app, [170.0, 170.0], Modifiers::ALT);
    assert!(app.ui.pen.drawing());
}

/// Pen + ⌥ while a path is being drawn, as in Reference: on the point just placed it pulls the next
/// segment's handle alone (a drag) or removes it (a click); on another anchor it converts it; off
/// the path it places a point. The path being drawn goes on throughout.
#[test]
fn pen_with_alt_edits_the_path_being_drawn() {
    let mut app = app(Tool::Pen);
    click(&mut app, [30.0, 30.0], Modifiers::NONE);
    // A smooth second point, its handles pulled out to the right and left.
    drag(&mut app, [90.0, 30.0], [110.0, 30.0], Modifiers::NONE);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!((k.in_ctrl, k.out_ctrl), (Point::new(70.0, 30.0), Point::new(110.0, 30.0)));
    // ⌥-drag on it: its out handle turns alone; the in handle (the segment drawn) stays.
    drag(&mut app, [90.0, 30.0], [90.0, 70.0], Modifiers::ALT);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!((k.in_ctrl, k.out_ctrl, k.smooth), (Point::new(70.0, 30.0), Point::new(90.0, 70.0), false), "the next direction alone");
    assert!(app.ui.pen.drawing(), "still drawing");
    // ⌥-click on it: the out handle is removed, the in handle kept.
    let n = steps(&app);
    click(&mut app, [90.0, 30.0], Modifiers::ALT);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!((k.in_ctrl, k.out_ctrl), (Point::new(70.0, 30.0), Point::new(90.0, 30.0)), "a corner on the side drawn next");
    assert_eq!(steps(&app), n + 1, "one history step");
    assert_eq!(work(&app).subpaths[0].knots.len(), 2, "no point was added");
    // ⌥ on the first point converts it; ⌥ off the path still draws on.
    drag(&mut app, [30.0, 30.0], [30.0, 50.0], Modifiers::ALT);
    assert!(work(&app).subpaths[0].knots[0].smooth, "⌥-drag on another anchor pulls out smooth handles");
    assert!(app.ui.pen.drawing());
    click(&mut app, [150.0, 150.0], Modifiers::ALT);
    assert_eq!(work(&app).subpaths[0].knots.len(), 3, "⌥ off the path adds a point to the path being drawn");
}

#[test]
fn modifiers_pick_the_pens_cursor_mode() {
    use super::{converting, direct};
    for tool in [Tool::Pen, Tool::FreeformPen, Tool::CurvaturePen, Tool::AddAnchorPoint, Tool::DeleteAnchorPoint, Tool::ConvertPoint] {
        assert!(direct(tool, Modifiers::COMMAND), "{tool:?} + ⌘ is Direct Selection (the white arrow)");
        assert!(!converting(tool, Modifiers::COMMAND | Modifiers::ALT), "{tool:?}: ⌘ wins over ⌥");
    }
    assert!(converting(Tool::Pen, Modifiers::ALT), "Pen + ⌥ is Convert Point (the caret)");
    assert!(!converting(Tool::CurvaturePen, Modifiers::ALT), "the Curvature Pen's ⌥ places a corner");
    assert!(!direct(Tool::Pen, Modifiers::NONE) && !converting(Tool::Pen, Modifiers::NONE));
}

/// The Pen's ⌘ and ⌥ show the paths' anchors, so there is something to aim at.
#[test]
fn the_pens_modifiers_show_the_anchors() {
    let app = app(Tool::Pen);
    assert!(!super::shows(&app, Modifiers::NONE), "the plain Pen shows outlines");
    assert!(super::shows(&app, Modifiers::ALT), "⌥: Convert Point's anchors");
    assert!(super::shows(&app, Modifiers::COMMAND), "⌘: Direct Selection's anchors");
}

#[test]
fn shape_layer_paths_are_edited_too() {
    let mut app = app(Tool::DirectSelection);
    let id = app.run("shape.create", json!({"kind": "rect", "rect": [20, 20, 60, 60], "fill": "#3070c0"})).unwrap()["layer"].as_u64().unwrap();
    drag(&mut app, [80.0, 80.0], [100.0, 90.0], Modifiers::NONE);
    assert_eq!(app.ui.direct_selection.target, Some(PathRef::Layer(id)));
    let info = app.run("shape.info", json!({"layer": id})).unwrap();
    assert_eq!(info["path"]["subpaths"][0]["knots"][2]["anchor"], json!([100.0, 90.0]));
    let b: [i64; 4] = serde_json::from_value(info["bounds"].clone()).unwrap();
    assert!(b[0] + b[2] >= 100 && b[1] + b[3] >= 90, "the shape re-rendered: {b:?}");
}

#[test]
fn the_convert_point_tool_converts_points_without_a_modifier() {
    let mut app = app(Tool::ConvertPoint);
    with_path(&mut app);
    let n = steps(&app);
    click(&mut app, [120.0, 40.0], Modifiers::NONE);
    assert_eq!(work(&app).subpaths[0].knots[1], photosplice_doc::Knot::corner(120.0, 40.0), "a click makes a corner");
    assert_eq!(steps(&app), n + 1);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 1]], "the converted anchor is selected");
    drag(&mut app, [40.0, 120.0], [40.0, 140.0], Modifiers::NONE);
    let k = work(&app).subpaths[0].knots[3];
    assert_eq!((k.in_ctrl, k.out_ctrl, k.smooth), (Point::new(40.0, 100.0), Point::new(40.0, 140.0), true), "a drag pulls out smooth handles");
    assert_eq!(steps(&app), n + 2, "one history step per press");
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 3]]);
    assert!(!app.ui.pen.drawing(), "the tool never starts a pen path");
    assert_eq!(app.ui.tool, Tool::ConvertPoint);
    assert!(app.session.undo() && app.session.undo());
    assert!(work(&app).subpaths[0].knots[1].smooth, "undo restores the smooth point");
}

#[test]
fn the_convert_point_tool_moves_a_handle_alone_and_ignores_empty_canvas_and_segments() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    // Select the smooth anchor with Direct Selection so its handles show.
    click(&mut app, [120.0, 40.0], Modifiers::NONE);
    app.ui.tool = Tool::ConvertPoint;
    drag(&mut app, [140.0, 40.0], [140.0, 70.0], Modifiers::NONE);
    let k = work(&app).subpaths[0].knots[1];
    assert_eq!((k.out_ctrl, k.in_ctrl, k.smooth), (Point::new(140.0, 70.0), Point::new(100.0, 40.0), false), "the handle moved without its twin");
    // Nothing happens on empty canvas or on a segment, and the tool keeps the event.
    let (before, n) = (work(&app), steps(&app));
    click(&mut app, [80.0, 80.0], Modifiers::NONE);
    drag(&mut app, [120.0, 80.0], [120.0, 100.0], Modifiers::NONE);
    assert!(app.ui.direct_selection.drag.is_none(), "no marquee");
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 1]], "the selection stays");
    assert_eq!((work(&app), steps(&app)), (before, n));
    assert!(!app.ui.pen.drawing() && app.drag.is_none(), "the press was not handed to another tool");
}

#[test]
fn the_convert_point_tool_with_command_is_direct_selection() {
    let mut app = app(Tool::ConvertPoint);
    with_path(&mut app);
    drag(&mut app, [40.5, 120.5], [50.5, 130.5], Modifiers::COMMAND);
    assert_eq!(anchor(&app, 3), Point::new(50.0, 130.0), "⌘-drag moves the anchor");
    assert!(work(&app).subpaths[0].knots[3].in_ctrl == work(&app).subpaths[0].knots[3].anchor, "and does not pull out handles");
    // A handle drag with ⌘ turns the smooth pair together, like Direct Selection.
    click(&mut app, [120.0, 40.0], Modifiers::COMMAND);
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 1]]);
    drag(&mut app, [140.0, 40.0], [120.0, 60.0], Modifiers::COMMAND);
    let k = work(&app).subpaths[0].knots[1];
    assert!((k.in_ctrl.x - 120.0).abs() < 1e-9 && (k.in_ctrl.y - 20.0).abs() < 1e-9, "the twin handle turned with it: {:?}", k.in_ctrl);
}

#[test]
fn the_convert_point_tool_shows_the_path_overlay() {
    let mut app = app(Tool::ConvertPoint);
    assert!(super::shows(&app, Modifiers::NONE), "anchors are drawn before any press");
    app.ui.tool = Tool::Pen;
    assert!(!super::shows(&app, Modifiers::NONE));
    assert!(super::shows(&app, Modifiers::COMMAND));
}

/// One key press through the canvas arrow keys, as egui delivers it.
fn press(app: &mut PhotospliceApp, key: egui::Key, mods: Modifiers) -> bool {
    let ctx = egui::Context::default();
    ctx.input_mut(|i| {
        i.modifiers = mods;
        i.events.push(egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: mods });
    });
    crate::move_mods::arrow_keys(app, &ctx)
}

/// #4486: the arrow keys nudge the selected anchors 1 px (⇧ 10 px), one history step per press,
/// as in Photoshop. With no anchor selected they leave the path alone.
#[test]
fn arrow_keys_nudge_the_selected_anchors() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    // The path stays targeted after a click on empty canvas, but no anchor is selected.
    click(&mut app, [40.0, 120.0], Modifiers::NONE);
    click(&mut app, [80.0, 80.0], Modifiers::NONE);
    assert_eq!(app.ui.direct_selection.target, Some(PathRef::Work));
    let n = steps(&app);
    assert!(!press(&mut app, egui::Key::ArrowRight, Modifiers::NONE), "no anchor selected: not Direct Selection's key");
    assert_eq!(steps(&app), n);
    click(&mut app, [40.0, 120.0], Modifiers::NONE);
    click(&mut app, [120.0, 120.0], Modifiers::SHIFT);
    let (before, n) = (work(&app), steps(&app));
    assert!(press(&mut app, egui::Key::ArrowRight, Modifiers::NONE));
    assert_eq!((anchor(&app, 2), anchor(&app, 3)), (Point::new(121.0, 120.0), Point::new(41.0, 120.0)));
    assert!(press(&mut app, egui::Key::ArrowDown, Modifiers::SHIFT));
    assert_eq!((anchor(&app, 2), anchor(&app, 3)), (Point::new(121.0, 130.0), Point::new(41.0, 130.0)), "⇧ nudges 10 px");
    assert_eq!(anchor(&app, 0), Point::new(40.0, 40.0), "unselected anchors stay");
    assert_eq!(steps(&app), n + 2, "one history step per press");
    assert!(app.session.undo() && app.session.undo());
    assert_eq!(work(&app), before);
}

/// #5475: ⇧ during an anchor drag locks it to 45°, whether it's held from the press or added later.
#[test]
fn shift_locks_an_anchor_drag_to_45_degrees() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    tool_event(&mut app, ToolEvent::Down { x: 40.0, y: 40.0, pressure: 1.0 }, Modifiers::NONE);
    tool_event(&mut app, ToolEvent::Move { x: 70.0, y: 44.0, pressure: 1.0 }, Modifiers::SHIFT);
    let Some(Drag::Edit { preview: Some(p), .. }) = &app.ui.direct_selection.drag else { panic!("dragging") };
    assert_eq!(p.subpaths[0].knots[0].anchor, Point::new(70.0, 40.0), "the preview is locked too");
    tool_event(&mut app, ToolEvent::Up { x: 100.0, y: 47.0 }, Modifiers::SHIFT);
    assert_eq!(anchor(&app, 0), Point::new(100.0, 40.0));

    // Diagonal, and without ⇧ the drag stays free.
    // (⇧ at the press would deselect the anchor, so it comes once the drag is under way.)
    tool_event(&mut app, ToolEvent::Down { x: 100.0, y: 40.0, pressure: 1.0 }, Modifiers::NONE);
    tool_event(&mut app, ToolEvent::Up { x: 131.0, y: 69.0 }, Modifiers::SHIFT);
    let a = anchor(&app, 0);
    assert!((a.x - 130.0).abs() < 1e-9 && (a.y - 70.0).abs() < 1e-9, "{a:?}");
    drag(&mut app, [130.0, 70.0], [140.0, 73.0], Modifiers::NONE);
    assert_eq!(anchor(&app, 0), Point::new(140.0, 73.0));
}

/// Delete with Direct Selection removes the selected anchors and the segments touching them, as
/// in Reference: the path opens there. It used to reach Edit › Clear, which deleted the layer.
#[test]
fn delete_removes_the_selected_anchors_not_the_shape_layer() {
    let mut app = app(Tool::DirectSelection);
    let id = app.run("shape.create", json!({"kind": "rect", "rect": [20, 20, 60, 60], "fill": "#3070c0"})).unwrap()["layer"].as_u64().unwrap();
    let layers = app.session.active().unwrap().doc.layers.len();
    click(&mut app, [80.0, 80.0], Modifiers::NONE);
    assert_eq!(app.ui.direct_selection.target, Some(PathRef::Layer(id)));
    assert_eq!(app.ui.direct_selection.anchors, vec![[0, 2]]);
    let n = steps(&app);
    assert_eq!(super::delete_selected_anchors(&mut app), Some(Ok(())));
    assert_eq!(app.session.active().unwrap().doc.layers.len(), layers, "the shape layer stays");
    let info = app.run("shape.info", json!({"layer": id})).unwrap();
    let sub = &info["path"]["subpaths"];
    assert_eq!(sub.as_array().map(Vec::len), Some(1));
    assert_eq!(sub[0]["closed"], json!(false), "the path opens where the anchor was");
    let anchors: Vec<_> = sub[0]["knots"].as_array().unwrap().iter().map(|k| k["anchor"].clone()).collect();
    assert_eq!(anchors, vec![json!([20.0, 80.0]), json!([20.0, 20.0]), json!([80.0, 20.0])], "from the anchor after the gap around");
    assert_eq!(steps(&app), n + 1, "one history step");
    assert!(app.ui.direct_selection.anchors.is_empty());
    assert_eq!(super::delete_selected_anchors(&mut app), None, "nothing selected: the key does what it otherwise does");
}

#[test]
fn deleting_anchors_splits_and_drops_what_they_held() {
    let mut app = app(Tool::DirectSelection);
    with_path(&mut app);
    let square = work(&app);
    let pts = |p: &Path| -> Vec<(bool, Vec<[f64; 2]>)> {
        p.subpaths.iter().map(|s| (s.closed, s.knots.iter().map(|k| [k.anchor.x, k.anchor.y]).collect())).collect()
    };
    // Two opposite corners of the closed square: two open runs of one anchor each.
    assert_eq!(pts(&super::without_anchors(&square, &[[0, 0], [0, 2]])), vec![(false, vec![[120.0, 40.0]]), (false, vec![[40.0, 120.0]])]);
    // Nothing of this subpath selected: unchanged, still closed.
    assert_eq!(super::without_anchors(&square, &[[1, 0], [0, 9]]), square);
    // An open path loses its middle: the two ends stay as separate runs.
    let open = Path::new(vec![photosplice_doc::vector::Subpath::polyline(&[(0.0, 0.0), (10.0, 0.0), (20.0, 0.0), (30.0, 0.0)])]);
    assert_eq!(pts(&super::without_anchors(&open, &[[0, 1]])), vec![(false, vec![[0.0, 0.0]]), (false, vec![[20.0, 0.0], [30.0, 0.0]])]);
    // Every anchor of the work path: it goes.
    click(&mut app, [40.0, 40.0], Modifiers::NONE);
    for at in [[120.0, 40.0], [120.0, 120.0], [40.0, 120.0]] {
        click(&mut app, at, Modifiers::SHIFT);
    }
    assert_eq!(app.ui.direct_selection.anchors.len(), 4);
    assert_eq!(super::delete_selected_anchors(&mut app), Some(Ok(())));
    assert!(app.session.active().unwrap().doc.work_path.is_none());
}
