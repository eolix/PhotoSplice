//! Blending Options for one smart filter (Layer › Smart Filter › Blending Options…, or a
//! double-click on the filter row's blending icon): the filter's Mode and Opacity, as in
//! Reference's "Blending Options (Gaussian Blur)" dialog. OK runs
//! `layer.smartFilter.blendingOptions` in one step.

use photosplice_doc::{BlendMode, LayerContent, LayerId};
use serde_json::{Map, Value, json};

use crate::PhotospliceApp;
use crate::state::DialogKind;

const MARK: &str = "__smartFilterBlend";
pub const COMMAND: &str = "layer.smartFilter.blendingOptions";

pub fn owns(fields: &Map<String, Value>) -> bool {
    fields.contains_key(MARK)
}

/// Opens the dialog for smart filter `index` (0 = bottom) of smart object `layer`, filled with
/// the filter's current mode and opacity.
pub fn open(app: &mut PhotospliceApp, layer: u64, index: usize) -> Result<Value, String> {
    let st = app.session.active().ok_or("no document open")?;
    let l = st.doc.layer(LayerId(layer)).ok_or("no such layer")?;
    let LayerContent::Smart(sm) = &l.content else { return Err("not a smart object".into()) };
    let f = sm.smart_filters.get(index).ok_or("no such smart filter")?;
    let name = crate::smart_ui::filter_label(f);
    let fields = json!({
        MARK: true, "__command": COMMAND,
        "__label": crate::i18n::fmt(tl!("Blending Options ({name})"), &[("name", &name)]),
        "layer": layer, "index": index, "mode": f.blend.label(), "opacity": (f.opacity * 100.0).round(),
    });
    let id = app.ui.open_dialog(DialogKind::Command, fields.as_object().cloned().unwrap_or_default());
    Ok(json!({"dialog": id}))
}

/// The menu item: the selected smart filter of the active smart object, else its top one.
pub fn open_from_menu(app: &mut PhotospliceApp, ctx: &egui::Context) -> Result<Value, String> {
    let st = app.session.active().ok_or("no document open")?;
    let active = st.active_layer;
    let l = active.and_then(|id| st.doc.layer(id)).ok_or("no active layer")?;
    let LayerContent::Smart(sm) = &l.content else { return Err("the active layer is not a smart object".into()) };
    let top = sm.smart_filters.len().checked_sub(1).ok_or("the smart object has no smart filters")?;
    let index = crate::smart_ui::selected(ctx, &st.doc, active).and_then(|(_, i)| i).unwrap_or(top);
    let layer = l.id.0;
    open(app, layer, index)
}

fn mode(f: &Map<String, Value>) -> BlendMode {
    f.get("mode")
        .and_then(Value::as_str)
        .and_then(photosplice_engine::commands::blend_from_str)
        .filter(|m| *m != BlendMode::PassThrough)
        .unwrap_or(BlendMode::Normal)
}

/// The `layer.smartFilter.blendingOptions` params the dialog stands for (opacity is a
/// percentage in the dialog).
pub fn params(f: &Map<String, Value>) -> Value {
    let opacity = f.get("opacity").and_then(Value::as_f64).filter(|o| o.is_finite()).unwrap_or(100.0).clamp(0.0, 100.0) / 100.0;
    json!({
        "layer": f.get("layer").cloned().unwrap_or(Value::Null),
        "index": f.get("index").cloned().unwrap_or(Value::Null),
        "blend": mode(f).label(),
        "opacity": opacity,
    })
}

pub fn body(ui: &mut egui::Ui, f: &mut Map<String, Value>) {
    let mut m = mode(f);
    ui.horizontal(|ui| {
        ui.label(tl!("Mode:"));
        let options: Vec<(BlendMode, &str)> = BlendMode::LAYER_MODES.into_iter().map(|m| (m, m.label())).collect();
        if crate::widgets::dropdown(ui, "smart-filter-blend-mode", &mut m, &options, 140.0) {
            f.insert("mode".into(), json!(m.label()));
        }
        ui.add_space(8.0);
        ui.label(tl!("Opacity:"));
        let mut o = f.get("opacity").and_then(Value::as_f64).unwrap_or(100.0) as f32;
        if crate::widgets::value_field(ui, &mut o, 0.0..=100.0, "%", 64.0).changed() {
            f.insert("opacity".into(), json!(o.clamp(0.0, 100.0)));
        }
    });
}

pub fn confirm(app: &mut PhotospliceApp, f: &Map<String, Value>) -> Result<Value, String> {
    app.run(COMMAND, params(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A smart object with Gaussian Blur under Offset: (app, smart object id).
    fn app() -> (PhotospliceApp, u64) {
        let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 16, "height": 16})).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        app.run("edit.fill", json!({"contents": "black"})).unwrap();
        let id = app.run("layer.smartObjects.convertToSmartObject", json!({})).unwrap()["layer"].as_u64().unwrap();
        app.run("filter.blur.gaussianBlur", json!({"radius": 1})).unwrap();
        app.run("filter.other.offset", json!({"horizontal": 2})).unwrap();
        (app, id)
    }

    fn filter(app: &PhotospliceApp, id: u64, i: usize) -> photosplice_doc::SmartFilter {
        match &app.session.active().unwrap().doc.layer(LayerId(id)).unwrap().content {
            LayerContent::Smart(sm) => sm.smart_filters[i].clone(),
            _ => panic!("not a smart object"),
        }
    }

    /// The menu opens the dialog on the top filter with its values; OK sets them in one step.
    #[test]
    fn the_menu_opens_the_top_filter_and_ok_sets_mode_and_opacity() {
        let (mut app, id) = app();
        let ctx = egui::Context::default();
        let r = crate::menus::invoke(&mut app, &ctx, COMMAND, json!({})).unwrap();
        let dialog = r["dialog"].as_u64().unwrap();
        let d = app.ui.dialog_mut(dialog).unwrap();
        assert_eq!(d.fields["__label"], "Blending Options (Offset)");
        assert_eq!((d.fields["index"].clone(), d.fields["mode"].clone(), d.fields["opacity"].clone()), (json!(1), json!("Normal"), json!(100.0)));
        d.fields.insert("mode".into(), json!("Multiply"));
        d.fields.insert("opacity".into(), json!(40.0));
        let steps = app.session.active().unwrap().history.past_len();
        crate::dialogs::confirm(&mut app, dialog).unwrap();
        let f = filter(&app, id, 1);
        assert_eq!(f.blend, BlendMode::Multiply);
        assert!((f.opacity - 0.4).abs() < 1e-6);
        assert_eq!(filter(&app, id, 0).blend, BlendMode::Normal, "the other filter is untouched");
        assert_eq!(app.session.active().unwrap().history.past_len(), steps + 1);
        // Params given (automation, Actions): no dialog.
        crate::menus::invoke(&mut app, &ctx, COMMAND, json!({"layer": id, "index": 0, "opacity": 0.5})).unwrap();
        assert!((filter(&app, id, 0).opacity - 0.5).abs() < 1e-6);
    }

    #[test]
    fn hostile_fields_are_clamped_or_refused() {
        let f = json!({MARK: true, "layer": 3, "index": 0, "mode": "Pass Through", "opacity": 250.0});
        assert_eq!(params(f.as_object().unwrap()), json!({"layer": 3, "index": 0, "blend": "Normal", "opacity": 1.0}));
        let (mut app, id) = app();
        assert!(open(&mut app, id, 9).is_err());
        assert!(open(&mut app, u64::MAX, 0).is_err());
        let bg = app.session.active().unwrap().doc.layers[0].id.0;
        assert!(open(&mut app, bg, 0).is_err());
    }
}
