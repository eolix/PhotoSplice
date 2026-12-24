//! The painting tools' Mode lists with Reference's Behind and Clear: which tools list them, where
//! they are greyed, what a greyed choice paints, and the keys that pick and step them.

use photosplice_color::BlendMode;
use serde_json::json;

use super::*;
use crate::state::Tool;

/// A 32 × 32 document (white Background) with a transparent layer above it, active, at `depth`.
fn app(tool: Tool, depth: u32) -> PhotospliceApp {
    let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), Default::default());
    app.run("file.new", json!({"width": 32, "height": 32, "depth": depth})).unwrap();
    app.run("layer.new.layer", json!({})).unwrap();
    app.ui.tool = tool;
    crate::paint_mouse::sync_tool_brush(&mut app);
    app
}

fn select_background(app: &mut PhotospliceApp) {
    let bg = app.session.active().unwrap().doc.layers[0].id;
    app.run("layer.select", json!({"layer": bg.0})).unwrap();
}

fn labels(app: &PhotospliceApp, tool: Tool) -> Vec<&'static str> {
    choices(app, tool).into_iter().map(|(_, l)| l).collect()
}

#[test]
fn behind_and_clear_follow_dissolve_on_the_tools_that_list_them() {
    let mut a = app(Tool::Brush, 8);
    for tool in [Tool::Brush, Tool::Pencil, Tool::PaintBucket] {
        assert_eq!(labels(&a, tool)[..5], ["Normal", "Dissolve", "Behind", "Clear", "Darken"], "{tool:?}");
    }
    for tool in [Tool::CloneStamp, Tool::PatternStamp, Tool::HistoryBrush] {
        assert_eq!(labels(&a, tool)[..4], ["Normal", "Dissolve", "Behind", "Darken"], "{tool:?}: Behind but no Clear");
    }
    // The live Gradient makes a fill layer: no Behind; the Classic gradient paints pixels: Behind.
    assert!(!labels(&a, Tool::Gradient).contains(&"Behind"));
    a.ui.tool_options.gradient_classic = true;
    assert_eq!(labels(&a, Tool::Gradient)[..4], ["Normal", "Dissolve", "Behind", "Darken"]);
    assert!(!labels(&a, Tool::Gradient).contains(&"Clear"));
    // Every list has every layer blend mode.
    assert_eq!(labels(&a, Tool::Brush).len(), BlendMode::LAYER_MODES.len() + 2);
}

#[test]
fn behind_and_clear_are_greyed_without_transparency() {
    let mut a = app(Tool::Brush, 8);
    for tool in [Tool::Brush, Tool::Pencil, Tool::CloneStamp, Tool::PaintBucket] {
        assert!(disabled(&a, tool).is_empty(), "{tool:?} on a transparent layer");
    }
    // Locked transparency.
    a.run("layer.setProps", json!({"locks": {"transparency": true}})).unwrap();
    assert_eq!(disabled(&a, Tool::Brush), [PaintMode::Behind, PaintMode::Clear]);
    a.run("layer.setProps", json!({"locks": {"transparency": false}})).unwrap();
    // A layer mask.
    a.run("layer.layerMask.revealAll", json!({})).unwrap();
    a.ui.mask_target = true;
    assert_eq!(disabled(&a, Tool::PaintBucket), [PaintMode::Behind, PaintMode::Clear], "a layer mask");
    a.ui.mask_target = false;
    // The Background.
    select_background(&mut a);
    for tool in [Tool::Brush, Tool::Pencil, Tool::CloneStamp, Tool::PatternStamp, Tool::HistoryBrush, Tool::PaintBucket] {
        assert_eq!(disabled(&a, tool), [PaintMode::Behind, PaintMode::Clear], "{tool:?} on the Background");
    }
    // No document.
    let none = PhotospliceApp::new(photosplice_engine::Session::new(), Default::default());
    assert!(!transparency_ok(&none, Tool::Brush));
    // RGB 32-bit: the Brush and Pencil lose them; the Paint Bucket keeps them.
    let b = app(Tool::Brush, 32);
    assert!(!transparency_ok(&b, Tool::Brush) && !transparency_ok(&b, Tool::Pencil));
    assert!(transparency_ok(&b, Tool::PaintBucket));
}

/// A chosen Behind or Clear stays chosen on a target that greys it, but the options bar shows
/// Normal and the tool paints Normal; back on a layer it applies again.
#[test]
fn a_greyed_choice_shows_and_paints_normal_and_is_kept() {
    let mut a = app(Tool::Brush, 8);
    set(&mut a, Tool::Brush, PaintMode::Behind);
    assert!(a.session.tools.brush.behind);
    assert_eq!(a.session.tools.brush.mode, BlendMode::Normal, "Behind names no blend");
    assert_eq!(shown(&a, Tool::Brush), PaintMode::Behind);
    let layer = a.session.active().unwrap().active_layer.unwrap();
    select_background(&mut a);
    assert_eq!(shown(&a, Tool::Brush), PaintMode::Blend(BlendMode::Normal));
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Behind);
    a.run("layer.select", json!({"layer": layer.0})).unwrap();
    assert_eq!(shown(&a, Tool::Brush), PaintMode::Behind);
    // Clear on the Pencil: a stroke clears on a layer and paints Normal on the Background.
    a.ui.tool = Tool::Pencil;
    crate::paint_mouse::sync_tool_brush(&mut a);
    set(&mut a, Tool::Pencil, PaintMode::Clear);
    assert!(a.ui.tool_options.pencil_clear);
    assert!(crate::paint_mouse::clears(&a, Tool::Pencil));
    select_background(&mut a);
    assert!(!crate::paint_mouse::clears(&a, Tool::Pencil));
    // The Paint Bucket and History Brush send what they show.
    a.ui.tool_options.bucket_mode = "clear".into();
    assert_eq!(param(&a, Tool::PaintBucket), json!("normal"));
    a.run("layer.select", json!({"layer": layer.0})).unwrap();
    assert_eq!(param(&a, Tool::PaintBucket), json!("clear"));
    a.ui.tool = Tool::HistoryBrush;
    crate::paint_mouse::sync_tool_brush(&mut a);
    set(&mut a, Tool::HistoryBrush, PaintMode::Behind);
    assert_eq!(crate::retouch_ui::history_params(&a)["mode"], json!("behind"));
    select_background(&mut a);
    assert_eq!(crate::retouch_ui::history_params(&a).get("mode"), None, "Normal is the default");
}

#[test]
fn picking_a_blend_mode_leaves_behind_and_clear_keeps_the_blend() {
    let mut a = app(Tool::Brush, 16);
    set(&mut a, Tool::Brush, PaintMode::Blend(BlendMode::Multiply));
    set(&mut a, Tool::Brush, PaintMode::Clear);
    assert!(a.ui.tool_options.brush_clear && !a.session.tools.brush.behind);
    assert_eq!(a.session.tools.brush.mode, BlendMode::Multiply, "Clear keeps the blend for later");
    set(&mut a, Tool::Brush, PaintMode::Behind);
    assert!(!a.ui.tool_options.brush_clear && a.session.tools.brush.behind);
    set(&mut a, Tool::Brush, PaintMode::Blend(BlendMode::Screen));
    assert!(!a.session.tools.brush.behind);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Blend(BlendMode::Screen));
    // A row the tool doesn't list is ignored: the stamps have no Clear.
    a.ui.tool = Tool::CloneStamp;
    crate::paint_mouse::sync_tool_brush(&mut a);
    set(&mut a, Tool::CloneStamp, PaintMode::Clear);
    assert_eq!(stored(&a, Tool::CloneStamp), PaintMode::Blend(BlendMode::Normal));
}

/// Each tool's Mode starts at Normal: a tool seen for the first time doesn't take another tool's
/// Behind (or blend mode).
#[test]
fn a_tool_seen_for_the_first_time_starts_in_normal() {
    let mut a = app(Tool::Brush, 8);
    set(&mut a, Tool::Brush, PaintMode::Behind);
    a.ui.tool = Tool::PatternStamp;
    crate::paint_mouse::sync_tool_brush(&mut a);
    assert_eq!(stored(&a, Tool::PatternStamp), PaintMode::Blend(BlendMode::Normal));
    a.ui.tool = Tool::Brush;
    crate::paint_mouse::sync_tool_brush(&mut a);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Behind, "the Brush keeps its own");
}

/// ⇧+ / ⇧− step through the list with Behind and Clear where the target takes them, and pass over
/// them where it greys them.
#[test]
fn shift_plus_steps_through_behind_and_clear_or_past_them() {
    let mut a = app(Tool::Brush, 8);
    set(&mut a, Tool::Brush, PaintMode::Blend(BlendMode::Dissolve));
    crate::blend_keys::press(&mut a, 1);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Behind);
    crate::blend_keys::press(&mut a, 1);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Clear);
    crate::blend_keys::press(&mut a, 1);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Blend(BlendMode::Darken));
    crate::blend_keys::press(&mut a, -1);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Clear);
    select_background(&mut a);
    set(&mut a, Tool::Brush, PaintMode::Blend(BlendMode::Dissolve));
    crate::blend_keys::press(&mut a, 1);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Blend(BlendMode::Darken), "greyed rows are passed over");
    // The Paint Bucket's list steps too.
    a.ui.tool = Tool::PaintBucket;
    crate::blend_keys::press(&mut a, 1);
    assert_eq!(a.ui.tool_options.bucket_mode, "dissolve");
}

/// ⇧⌥Q picks Behind and ⇧⌥R Clear where the tool lists them and the target takes them.
#[test]
fn shift_alt_q_and_r_pick_behind_and_clear() {
    let ctx = egui::Context::default();
    let key = |a: &mut PhotospliceApp, key: egui::Key| {
        let m = egui::Modifiers::SHIFT | egui::Modifiers::ALT;
        let raw = egui::RawInput {
            events: vec![egui::Event::ModifiersChanged(m), egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: m }],
            ..Default::default()
        };
        ctx.begin_pass(raw);
        crate::blend_keys::handle(a, &ctx);
        ctx.end_pass().textures_delta.clear();
    };
    let mut a = app(Tool::Brush, 8);
    key(&mut a, egui::Key::Q);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Behind);
    key(&mut a, egui::Key::R);
    assert_eq!(stored(&a, Tool::Brush), PaintMode::Clear);
    // The Clone Stamp has no Clear.
    a.ui.tool = Tool::CloneStamp;
    crate::paint_mouse::sync_tool_brush(&mut a);
    key(&mut a, egui::Key::R);
    assert_eq!(stored(&a, Tool::CloneStamp), PaintMode::Blend(BlendMode::Normal));
    key(&mut a, egui::Key::Q);
    assert_eq!(stored(&a, Tool::CloneStamp), PaintMode::Behind);
    // On the Background they pick nothing.
    a.ui.tool = Tool::PaintBucket;
    select_background(&mut a);
    key(&mut a, egui::Key::Q);
    assert_eq!(a.ui.tool_options.bucket_mode, "normal");
}

#[test]
fn fill_and_stroke_dialogs_drop_preserve_transparency_with_behind_and_clear() {
    for mode in ["behind", "clear"] {
        let mut p = json!({"mode": mode, "opacity": 100, "preserveTransparency": true});
        crate::dialog_blend_ui::params_mode(&mut p);
        assert_eq!(p.get("preserveTransparency"), None, "{mode}");
    }
    let mut p = json!({"mode": "multiply", "preserveTransparency": true});
    crate::dialog_blend_ui::params_mode(&mut p);
    assert_eq!(p["preserveTransparency"], json!(true));
    // A remembered Behind or Clear is a valid choice to restore.
    assert!(crate::dialog_blend_ui::valid("mode", &json!("behind")));
    assert!(crate::dialog_blend_ui::valid("mode", &json!("clear")));
    assert!(!crate::dialog_blend_ui::valid("mode", &json!("passThrough")));
}

#[test]
fn mode_words_round_trip() {
    for (mode, _) in choices(&app(Tool::Brush, 8), Tool::Brush) {
        assert_eq!(PaintMode::from_word(&mode.word()), Some(mode), "{mode:?}");
    }
    assert_eq!(PaintMode::from_word("BEHIND"), Some(PaintMode::Behind));
    assert_eq!(PaintMode::from_word("bogus"), None);
}
