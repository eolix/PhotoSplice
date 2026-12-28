//! Path type's X, O and side on the canvas, dragged with the path selection tools as in
//! Reference.

use egui::Modifiers;
use photosplice_doc::LayerContent;
use photosplice_doc::text::TextShape;
use photosplice_doc::vector::{Path, Subpath};
use serde_json::json;

use crate::PhotospliceApp;
use crate::canvas::{ToolEvent, tool_event};
use crate::state::Tool;

/// A 300 × 200 document at 100 % with "Hello path" on a straight path from (10, 100) to
/// (290, 100).
fn app(tool: Tool) -> PhotospliceApp {
    let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
    app.session.execute("file.new", json!({"width": 300, "height": 200})).unwrap();
    app.sync_views();
    app.run("type.create", json!({"x": 20, "y": 70, "text": "Hello path", "size": 24, "color": "#000000"})).unwrap();
    app.session
        .edit("path", |doc, _| {
            doc.work_path = Some(Path::new(vec![Subpath::polyline(&[(10.0, 100.0), (290.0, 100.0)])]));
            Ok(())
        })
        .unwrap();
    app.run("type.attachToPath", json!({})).unwrap();
    app.ui.tool = tool;
    app
}

/// The path type's start, end and side.
fn range(app: &PhotospliceApp) -> (f32, Option<f32>, bool) {
    let st = app.session.active().unwrap();
    let l = st.active_layer.and_then(|id| st.doc.layer(id)).unwrap();
    match &l.content {
        LayerContent::Text(t) => match t.shape {
            TextShape::Path { start, end, flip, .. } => (start, end, flip),
            _ => panic!("not on a path"),
        },
        _ => panic!("not type"),
    }
}

fn steps(app: &PhotospliceApp) -> usize {
    app.session.active().unwrap().history.entries().len()
}

fn drag(app: &mut PhotospliceApp, from: [f64; 2], to: [[f64; 2]; 2]) {
    tool_event(app, ToolEvent::Down { x: from[0], y: from[1], pressure: 1.0 }, Modifiers::NONE);
    for p in to {
        tool_event(app, ToolEvent::Move { x: p[0], y: p[1], pressure: 1.0 }, Modifiers::NONE);
    }
    tool_event(app, ToolEvent::Up { x: to[1][0], y: to[1][1] }, Modifiers::NONE);
}

#[test]
fn dragging_the_x_slides_the_start_in_one_step() {
    let mut app = app(Tool::PathSelection);
    assert!(crate::type_path_ui::hovers(&app, [10.0, 100.0]), "the X");
    assert!(!crate::type_path_ui::hovers(&app, [150.0, 180.0]));
    let n = steps(&app);
    drag(&mut app, [10.0, 100.0], [[40.0, 101.0], [70.0, 102.0]]);
    let (start, end, flip) = range(&app);
    assert!((start - 60.0).abs() < 0.5 && end.is_none() && !flip, "{start} {end:?} {flip}");
    assert_eq!(steps(&app), n + 1, "one history step");
    assert!(app.ui.type_path.is_none());
    assert!(app.session.undo());
    assert_eq!(range(&app).0, 0.0);
}

#[test]
fn dragging_the_o_moves_the_end_and_across_the_path_flips() {
    let mut app = app(Tool::DirectSelection);
    // The O sits at the path's end.
    drag(&mut app, [290.0, 100.0], [[250.0, 100.0], [200.0, 100.0]]);
    let (_, end, _) = range(&app);
    assert!(end.is_some_and(|e| (e - 190.0).abs() < 0.5), "{end:?}");
    // The type, pressed on the path and dragged below it, hangs below; back up, above again.
    drag(&mut app, [120.0, 100.0], [[120.0, 110.0], [120.0, 115.0]]);
    assert!(range(&app).2, "flipped");
    drag(&mut app, [120.0, 100.0], [[120.0, 95.0], [120.0, 85.0]]);
    assert!(!range(&app).2);
}

#[test]
fn a_click_changes_nothing_and_other_tools_leave_path_type_alone() {
    let mut app = app(Tool::PathSelection);
    let n = steps(&app);
    drag(&mut app, [10.0, 100.0], [[10.0, 100.0], [10.0, 100.0]]);
    assert_eq!(steps(&app), n);
    let mut other = self::app(Tool::Move);
    assert!(!crate::type_path_ui::hovers(&other, [10.0, 100.0]));
    assert!(!crate::type_path_ui::pointer(&mut other, ToolEvent::Down { x: 10.0, y: 100.0, pressure: 1.0 }, Modifiers::NONE));
}
