//! Layer Style › Contour Editor, as Reference opens it from a contour's preview (issue #17): the
//! mapping curve to edit (click to add a point, drag to move one, drag it off the graph or
//! right-click to remove it), the selected point's Input and Output and its Corner switch, a
//! preset to start from, and Load… / Save… of `.shc` contour files. The editor stacks on the
//! Layer Style dialog; the canvas previews the curve it holds, and OK writes it into the effect
//! (the dialog's OK applies it). The preview leaves a request in the dialog's fields
//! (`__editContour`) that [`take_request`] turns into an editor once the dialog is drawn.

use egui::{Pos2, Rect, Sense, Stroke, Vec2, pos2, vec2};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::state::DialogKind;
use crate::theme::Tokens;
use crate::{PhotospliceApp, widgets};

/// The editor's binding to its Layer Style dialog.
const TARGET: &str = "__layerStyleContour";
/// A contour preview's request, in the Layer Style dialog's fields.
pub(crate) const REQUEST: &str = "__editContour";
/// Side of the mapping graph, in points.
const SIDE: f32 = 220.0;
/// egui memory key holding the graph's rectangle (tests and automation).
pub(crate) const RECT_KEY: &str = "contour-editor-graph";
/// How close (in points) a press must land to grab a point.
const GRAB: f32 = 7.0;
/// How far past the graph a dragged point must go to be removed.
const OFF: f32 = 18.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Target {
    parent: u64,
    effect: String,
    field: String,
}

fn target(fields: &Map<String, Value>) -> Option<Target> {
    serde_json::from_value(fields.get(TARGET)?.clone()).ok()
}

pub(crate) fn owns(fields: &Map<String, Value>) -> bool {
    fields.contains_key(TARGET)
}

pub(crate) fn child_of(fields: &Map<String, Value>, parent: u64) -> bool {
    target(fields).is_some_and(|t| t.parent == parent)
}

/// A curve: its points (input, output in `0..=1`, sorted by input) and corner switches.
#[derive(Clone, Debug, PartialEq)]
struct Curve {
    points: Vec<[f32; 2]>,
    corners: Vec<bool>,
}

impl Curve {
    fn linear() -> Self {
        Curve { points: vec![[0.0, 0.0], [1.0, 1.0]], corners: vec![false, false] }
    }

    /// The curve a `contour` param names (a preset's name or a curve object).
    fn of_param(v: &Value) -> Option<(String, Self)> {
        let c = photosplice_engine::layer_style::contour_from_param(v)?;
        Some(match c {
            photosplice_doc::effects::Contour::Linear => ("Linear".into(), Curve::linear()),
            photosplice_doc::effects::Contour::Custom { ref name, ref points, .. } => {
                let corners = (0..points.len()).map(|i| c.is_corner(i)).collect();
                (name.clone(), Curve { points: points.iter().map(|p| [p.input, p.output]).collect(), corners })
            }
        })
    }

    fn of_fields(f: &Map<String, Value>) -> Self {
        let points: Vec<[f32; 2]> = f
            .get("points")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|p| Some([p.get(0)?.as_f64()? as f32, p.get(1)?.as_f64()? as f32])).collect())
            .unwrap_or_default();
        if points.len() < 2 {
            return Curve::linear();
        }
        let corners = (0..points.len()).map(|i| f.get("corners").and_then(|c| c.get(i)).and_then(Value::as_bool).unwrap_or(false)).collect();
        Curve { points, corners }
    }

    fn store(&self, f: &mut Map<String, Value>) {
        let r = |v: f32| (f64::from(v.clamp(0.0, 1.0)) * 1000.0).round() / 1000.0;
        f.insert("points".into(), json!(self.points.iter().map(|p| [r(p[0]), r(p[1])]).collect::<Vec<_>>()));
        f.insert("corners".into(), json!(self.corners));
    }

    /// The `contour` param: a preset's name when the curve is that preset, else the curve.
    fn param(&self, name: &str) -> Option<Value> {
        let v = json!({"name": name, "points": self.points, "corners": self.corners});
        photosplice_engine::layer_style::contour_from_param(&v).map(|c| photosplice_engine::layer_style::contour_param(&c))
    }

    /// The curve as the effects apply it, sampled `0..=1`.
    fn lut(&self) -> Vec<f32> {
        let pts: Vec<photosplice_doc::adjust::CurvePoint> =
            self.points.iter().map(|p| photosplice_doc::adjust::CurvePoint { input: p[0], output: p[1] }).collect();
        photosplice_compose::adjust::contour_curve_lut(&pts, &self.corners)
    }
}

/// The contour `field` of effect row `effect` holds in Layer Style dialog `parent`.
fn current(app: &PhotospliceApp, parent: u64, effect: &str, field: &str) -> Result<(String, Curve), String> {
    let d = app.ui.dialogs.iter().find(|d| d.id == parent && d.kind == DialogKind::LayerStyle).ok_or("no such Layer Style dialog")?;
    if !crate::layer_style::is_contour(effect, field) {
        return Err(format!("`{field}` is not a contour of the {effect} effect"));
    }
    let v = d.fields.get(&format!("p:{effect}")).and_then(|p| p.get(field)).cloned().unwrap_or(json!("Linear"));
    Curve::of_param(&v).ok_or_else(|| format!("unreadable contour in the {effect} effect"))
}

/// Opens the editor on contour `field` of effect row `effect` of Layer Style dialog `parent`.
pub(crate) fn open(app: &mut PhotospliceApp, parent: u64, effect: &str, field: &str) -> Result<u64, String> {
    if app.ui.dialogs.last().map(|d| d.id) != Some(parent) {
        return Err("the Layer Style dialog must be the top dialog".into());
    }
    let (name, curve) = current(app, parent, effect, field)?;
    let mut f = Map::new();
    f.insert("__label".into(), json!("Contour Editor"));
    f.insert(TARGET.into(), serde_json::to_value(Target { parent, effect: effect.into(), field: field.into() }).map_err(|e| e.to_string())?);
    f.insert("name".into(), json!(name));
    f.insert("selected".into(), json!(0));
    curve.store(&mut f);
    Ok(app.ui.open_dialog(DialogKind::Command, f))
}

/// Opens the editor a contour preview of dialog `parent` asked for, if any.
pub(crate) fn take_request(app: &mut PhotospliceApp, parent: u64) -> Result<(), String> {
    let Some(d) = app.ui.dialogs.iter_mut().find(|d| d.id == parent && d.kind == DialogKind::LayerStyle) else { return Ok(()) };
    let Some(request) = d.fields.remove(REQUEST) else { return Ok(()) };
    let (Some(effect), Some(field)) = (request.get("effect").and_then(Value::as_str), request.get("field").and_then(Value::as_str)) else {
        return Err("invalid Layer Style contour request".into());
    };
    let (effect, field) = (effect.to_string(), field.to_string());
    open(app, parent, &effect, &field).map(|_| ())
}

/// A Layer Style contour row's library menu asking for something (`{"action", "name"?}`): Load,
/// Replace, Save or Reset Contours, or Delete Contour.
pub(crate) const LIBRARY: &str = "__contourLibrary";

/// Carries out the library request a contour row of dialog `parent` made, if any.
pub(crate) fn take_library_request(app: &mut PhotospliceApp, parent: u64) -> Result<(), String> {
    let Some(d) = app.ui.dialogs.iter_mut().find(|d| d.id == parent && d.kind == DialogKind::LayerStyle) else { return Ok(()) };
    let Some(request) = d.fields.remove(LIBRARY) else { return Ok(()) };
    let action = request.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    let data = |bytes: &[u8]| photosplice_engine::paint::tile::b64_encode(bytes);
    match action.as_str() {
        "load" | "replace" => {
            let mode = if action == "replace" { "replace" } else { "append" };
            app.pick_file_bytes_filtered(&["shc"], move |app, name, bytes| {
                app.run("contour.presets.load", json!({"data": data(&bytes), "mode": mode})).map_err(|e| format!("{name}: {e}"))
            })
            .map(|_| ())
        }
        "save" => {
            let r = app.run("contour.presets.save", json!({})).map_err(|e| e.to_string())?;
            let bytes = r.get("data").and_then(Value::as_str).and_then(photosplice_engine::paint::tile::b64_decode).ok_or("the contours came back empty")?;
            app.pick_save("Contours.shc", move |app, path| {
                let write = app.services.write.as_mut().ok_or("no writer configured")?;
                write(&path, &bytes)?;
                Ok(json!({"path": path}))
            })
            .map(|_| ())
        }
        "reset" => app.run("contour.presets.reset", json!({})).map(|_| ()).map_err(|e| e.to_string()),
        "delete" => {
            let name = request.get("name").and_then(Value::as_str).ok_or("which contour to delete?")?;
            app.run("contour.presets.delete", json!({"name": name})).map(|_| ()).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown contour library request `{other}`")),
    }
}

/// New…: the editor's curve joins the user's contours (the picker lists it after the built-in
/// ones), named as the editor names it ("Contour N" for a plain Custom curve).
fn add_to_library(app: &mut PhotospliceApp, f: &mut Map<String, Value>) -> Result<Value, String> {
    let v = chosen(f).ok_or("invalid contour")?;
    let r = app.run("contour.presets.add", json!({"contour": v})).map_err(|e| e.to_string())?;
    if let Some(name) = r.get("name").and_then(Value::as_str) {
        f.insert("name".into(), json!(name));
        app.ui.status = crate::i18n::fmt(tl!("Contour \"{name}\" added to the contours"), &[("name", name)]);
        app.ui.status_error = false;
    }
    Ok(r)
}

/// The param the editor's curve makes.
fn chosen(fields: &Map<String, Value>) -> Option<Value> {
    let name = fields.get("name").and_then(Value::as_str).unwrap_or("Custom");
    Curve::of_fields(fields).param(name)
}

/// `fields` of Layer Style dialog `parent` with the curve its editor holds (canvas preview).
pub(crate) fn preview_into(app: &PhotospliceApp, parent: u64, fields: &mut Map<String, Value>) {
    let Some((t, v)) = app.ui.dialogs.iter().rev().find(|d| child_of(&d.fields, parent)).and_then(|d| Some((target(&d.fields)?, chosen(&d.fields)?))) else {
        return;
    };
    if let Some(Value::Object(p)) = fields.get_mut(&format!("p:{}", t.effect)) {
        p.insert(t.field, v);
    }
}

/// OK: the curve goes into the effect, in the Layer Style dialog (applied with it).
pub(crate) fn confirm(app: &mut PhotospliceApp, fields: &Map<String, Value>) -> Result<Value, String> {
    let t = target(fields).ok_or("editor has no Layer Style target")?;
    current(app, t.parent, &t.effect, &t.field)?;
    let v = chosen(fields).ok_or("invalid contour")?;
    let d = app.ui.dialogs.iter_mut().find(|d| d.id == t.parent).ok_or("no such Layer Style dialog")?;
    match d.fields.get_mut(&format!("p:{}", t.effect)) {
        Some(Value::Object(p)) => {
            p.insert(t.field, v);
            Ok(Value::Null)
        }
        _ => Err(format!("the Layer Style dialog has no {} effect", t.effect)),
    }
}

/// Editors whose Layer Style dialog is gone close.
pub(crate) fn prune(app: &mut PhotospliceApp) {
    let open: Vec<u64> = app.ui.dialogs.iter().filter(|d| d.kind == DialogKind::LayerStyle).map(|d| d.id).collect();
    app.ui.dialogs.retain(|d| target(&d.fields).is_none_or(|t| open.contains(&t.parent)));
}

/// Load…: the first contour of a chosen `.shc` file replaces the curve.
fn load(app: &mut PhotospliceApp, id: u64) -> Result<Value, String> {
    app.pick_file_bytes_filtered(&["shc"], move |app, name, bytes| {
        let contours = photosplice_engine::layer_style::contours_from_shc(&bytes).map_err(|e| format!("{name}: {e}"))?;
        let v = contours.first().ok_or_else(|| format!("{name}: no contour in the file"))?;
        let (cname, curve) = Curve::of_param(v).ok_or_else(|| format!("{name}: unreadable contour"))?;
        let d = app.ui.dialogs.iter_mut().find(|d| d.id == id).ok_or("the Contour Editor closed")?;
        d.fields.insert("name".into(), json!(cname));
        d.fields.insert("selected".into(), json!(0));
        curve.store(&mut d.fields);
        Ok(Value::Null)
    })
}

/// Save…: the curve as an `.shc` file.
fn save(app: &mut PhotospliceApp, fields: &Map<String, Value>) -> Result<Value, String> {
    let name = fields.get("name").and_then(Value::as_str).unwrap_or("Custom").to_string();
    let v = chosen(fields).ok_or("invalid contour")?;
    let contour = photosplice_engine::layer_style::contour_from_param(&v).ok_or("invalid contour")?;
    let bytes = photosplice_engine::layer_style::contour_to_shc(&contour).map_err(|e| e.to_string())?;
    let file = format!("{}.shc", if name.trim().is_empty() { "Contour" } else { name.trim() });
    app.pick_save(&file, move |app, path| {
        let write = app.services.write.as_mut().ok_or("no writer configured")?;
        write(&path, &bytes)?;
        Ok(json!({"path": path}))
    })
}

/// The editor's body (OK / Cancel come from the dialog frame).
pub(crate) fn body(app: &mut PhotospliceApp, ui: &mut egui::Ui, f: &mut Map<String, Value>, id: u64) {
    let t = Tokens::get(ui.ctx());
    let mut curve = Curve::of_fields(f);
    let mut selected = f.get("selected").and_then(Value::as_u64).map_or(0, |s| s as usize).min(curve.points.len().saturating_sub(1));
    let before = (curve.clone(), selected);
    let mut action: Option<&str> = None;
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            // Preset: a built-in curve to start from (the current one listed under its name).
            ui.horizontal(|ui| {
                widgets::form_label(ui, "Preset", 48.0);
                let name = f.get("name").and_then(Value::as_str).unwrap_or("Custom").to_string();
                let presets = photosplice_engine::layer_style::CONTOURS;
                let mut cur = if presets.iter().any(|(n, _)| *n == name) { name.clone() } else { "\u{0}custom".to_string() };
                let mut opts: Vec<(String, &str)> = presets.iter().map(|(n, _)| (n.to_string(), *n)).collect();
                if cur == "\u{0}custom" {
                    opts.push((cur.clone(), name.as_str()));
                }
                if widgets::dropdown(ui, "contour-editor-preset", &mut cur, &opts, 170.0)
                    && cur != "\u{0}custom"
                    && let Some((n, c)) = Curve::of_param(&json!(cur))
                {
                    curve = c;
                    selected = 0;
                    f.insert("name".into(), json!(n));
                }
            });
            ui.add_space(6.0);
            graph(ui, &mut curve, &mut selected, &t);
            ui.add_space(6.0);
            // The selected point: Input and Output in percent, and Corner.
            ui.horizontal(|ui| {
                let n = curve.points.len();
                let lo = if selected == 0 { 0.0 } else { curve.points.get(selected - 1).map_or(0.0, |p| p[0]) + 0.001 };
                let hi = if selected + 1 >= n { 1.0 } else { curve.points.get(selected + 1).map_or(1.0, |p| p[0]) - 0.001 };
                if let Some(p) = curve.points.get_mut(selected) {
                    let mut input = p[0] * 100.0;
                    widgets::form_label(ui, "Input", 48.0);
                    if widgets::value_field(ui, &mut input, 0.0..=100.0, "%", 52.0).changed() {
                        p[0] = (input / 100.0).clamp(lo.min(hi), hi.max(lo));
                    }
                    ui.add_space(8.0);
                    let mut output = p[1] * 100.0;
                    widgets::form_label(ui, "Output", 48.0);
                    if widgets::value_field(ui, &mut output, 0.0..=100.0, "%", 52.0).changed() {
                        p[1] = (output / 100.0).clamp(0.0, 1.0);
                    }
                }
                ui.add_space(8.0);
                if let Some(c) = curve.corners.get_mut(selected) {
                    widgets::checkbox(ui, c, "Corner");
                }
            });
        });
        ui.add_space(12.0);
        ui.vertical(|ui| {
            let w = widgets::button_width(ui, &["Load…", "Save…", "New…"]).max(80.0);
            if widgets::secondary_button(ui, tl!("Load…"), w).clicked() {
                action = Some("load");
            }
            if widgets::secondary_button(ui, tl!("Save…"), w).clicked() {
                action = Some("save");
            }
            if widgets::secondary_button(ui, tl!("New…"), w).clicked() {
                action = Some("new");
            }
        });
    });
    if (curve.clone(), selected) != before {
        if curve != before.0
            && before.0.points.len() == curve.points.len()
            && f.get("name").and_then(Value::as_str).is_some_and(|n| photosplice_engine::layer_style::CONTOURS.iter().any(|(p, _)| *p == n))
        {
            // An edited preset is a curve of its own.
            f.insert("name".into(), json!("Custom"));
        }
        curve.store(f);
        f.insert("selected".into(), json!(selected));
    }
    let result = match action {
        Some("load") => Some(load(app, id)),
        Some("save") => Some(save(app, f)),
        Some("new") => Some(add_to_library(app, f)),
        _ => None,
    };
    if let Some(Err(e)) = result {
        app.ui.status = e;
        app.ui.status_error = true;
    }
}

/// The mapping graph: a grid, the curve as the effects apply it, and its points.
fn graph(ui: &mut egui::Ui, curve: &mut Curve, selected: &mut usize, t: &Tokens) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(SIDE), Sense::click_and_drag());
    ui.data_mut(|d| d.insert_temp(egui::Id::new(RECT_KEY), rect));
    let to_screen = |p: [f32; 2]| pos2(rect.left() + p[0] * rect.width(), rect.bottom() - p[1] * rect.height());
    let to_curve = |s: Pos2| [((s.x - rect.left()) / rect.width()).clamp(0.0, 1.0), ((rect.bottom() - s.y) / rect.height()).clamp(0.0, 1.0)];
    let painter = ui.painter_at(rect.expand(6.0));
    painter.rect_filled(rect, 2.0, t.field);
    for i in 1..10 {
        let k = i as f32 / 10.0;
        let grid = Stroke::new(1.0, t.field_border.gamma_multiply(0.6));
        painter.line_segment([pos2(rect.left() + k * rect.width(), rect.top()), pos2(rect.left() + k * rect.width(), rect.bottom())], grid);
        painter.line_segment([pos2(rect.left(), rect.top() + k * rect.height()), pos2(rect.right(), rect.top() + k * rect.height())], grid);
    }
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0, t.field_border), egui::StrokeKind::Inside);

    let nearest = |at: Pos2, pts: &[[f32; 2]]| {
        pts.iter().enumerate().map(|(i, p)| (i, to_screen(*p).distance(at))).filter(|(_, d)| *d <= GRAB).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i)
    };
    let drag_id = resp.id.with("dragging");
    if resp.drag_started()
        && let Some(at) = ui.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos())
    {
        let grabbed = nearest(at, &curve.points);
        if let Some(i) = grabbed {
            *selected = i;
        }
        ui.data_mut(|d| d.insert_temp(drag_id, grabbed));
    }
    let dragging: Option<usize> = ui.data(|d| d.get_temp(drag_id)).flatten();
    if let (Some(i), Some(at)) = (dragging, resp.interact_pointer_pos().filter(|_| resp.dragged())) {
        let n = curve.points.len();
        let lo = if i == 0 { 0.0 } else { curve.points.get(i - 1).map_or(0.0, |p| p[0]) + 0.001 };
        let hi = if i + 1 >= n { 1.0 } else { curve.points.get(i + 1).map_or(1.0, |p| p[0]) - 0.001 };
        if let Some(p) = curve.points.get_mut(i) {
            let c = to_curve(at);
            *p = [c[0].clamp(lo.min(hi), hi.max(lo)), c[1]];
        }
    }
    if resp.drag_stopped() {
        // Dragged off the graph: removed (a curve keeps two points).
        if let (Some(i), Some(at)) = (dragging, ui.input(|i| i.pointer.interact_pos()))
            && !rect.expand(OFF).contains(at)
            && curve.points.len() > 2
        {
            curve.points.remove(i);
            curve.corners.remove(i.min(curve.corners.len().saturating_sub(1)));
            *selected = i.min(curve.points.len() - 1);
        }
        ui.data_mut(|d| d.insert_temp::<Option<usize>>(drag_id, None));
    }
    if resp.clicked()
        && let Some(at) = resp.interact_pointer_pos()
    {
        match nearest(at, &curve.points) {
            Some(i) => *selected = i,
            None if curve.points.len() < photosplice_engine::layer_style::MAX_CONTOUR_POINTS => {
                let c = to_curve(at);
                let i = curve.points.iter().position(|p| p[0] > c[0]).unwrap_or(curve.points.len());
                if curve.points.iter().all(|p| (p[0] - c[0]).abs() > 0.002) {
                    curve.points.insert(i, c);
                    curve.corners.insert(i, false);
                    *selected = i;
                }
            }
            None => {}
        }
    }
    if resp.secondary_clicked()
        && let Some(at) = resp.interact_pointer_pos()
        && let Some(i) = nearest(at, &curve.points)
        && curve.points.len() > 2
    {
        curve.points.remove(i);
        curve.corners.remove(i.min(curve.corners.len().saturating_sub(1)));
        *selected = i.min(curve.points.len() - 1);
    }

    let lut = curve.lut();
    let last = lut.len().saturating_sub(1).max(1) as f32;
    let line: Vec<Pos2> = lut.iter().enumerate().map(|(i, v)| to_screen([i as f32 / last, *v])).collect();
    painter.add(egui::Shape::line(line, Stroke::new(1.5, t.text)));
    for (i, p) in curve.points.iter().enumerate() {
        let at = to_screen(*p);
        let corner = curve.corners.get(i).copied().unwrap_or(false);
        let fill = if i == *selected { t.text } else { t.field };
        if corner {
            painter.rect(Rect::from_center_size(at, vec2(7.0, 7.0)), 0.0, fill, Stroke::new(1.2, t.text), egui::StrokeKind::Middle);
        } else {
            painter.circle(at, 3.5, fill, Stroke::new(1.2, t.text));
        }
    }
    resp.on_hover_text(tl!("Click to add a point, drag it off the graph or right-click to remove it"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_styled_layer(effect: &str) -> (PhotospliceApp, u64) {
        let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 32, "height": 32})).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let layer = app.session.active().unwrap().active_layer.unwrap();
        let params = crate::layer_style::defaults_of(effect);
        app.run("layer.layerStyle.replace", json!({"layer": layer.0, "effects": [{"kind": effect, "params": params}]})).unwrap();
        let parent = crate::layer_style::open(&mut app, Some(effect)).unwrap();
        (app, parent)
    }

    /// The editor opens from the dialog's request on the effect's contour, previews and writes
    /// back an edited curve (a preset edited becomes a curve of its own), and closes with it.
    #[test]
    fn a_contour_is_edited_previewed_and_written_back() {
        let (mut app, parent) = app_with_styled_layer("bevelEmboss");
        let d = app.ui.dialogs.iter_mut().find(|d| d.id == parent).unwrap();
        d.fields.insert(REQUEST.into(), json!({"effect": "bevelEmboss", "field": "glossContour"}));
        crate::layer_style::color_picker::take_request(&mut app, parent).unwrap();
        let editor = app.ui.dialogs.last().unwrap().id;
        assert!(owns(&app.ui.dialogs.last().unwrap().fields));
        assert_eq!(Curve::of_fields(&app.ui.dialogs.last().unwrap().fields), Curve::linear());
        assert!(open(&mut app, parent, "bevelEmboss", "size").is_err(), "not a contour");
        // A raised middle point, a corner.
        let f = &mut app.ui.dialogs.last_mut().unwrap().fields;
        Curve { points: vec![[0.0, 0.0], [0.5, 0.8], [1.0, 1.0]], corners: vec![false, true, false] }.store(f);
        f.insert("name".into(), json!("Custom"));
        let fields = app.ui.dialogs.iter().find(|d| d.id == parent).unwrap().fields.clone();
        let shown = crate::layer_style::color_picker::preview_fields(&app, parent, &fields);
        assert_eq!(shown["p:bevelEmboss"]["glossContour"]["points"], json!([[0.0, 0.0], [0.5, 0.8], [1.0, 1.0]]));
        assert!(crate::dialogs::confirm(&mut app, parent).is_err(), "the editor first");
        crate::dialogs::confirm(&mut app, editor).unwrap();
        let p = &app.ui.dialogs.iter().find(|d| d.id == parent).unwrap().fields["p:bevelEmboss"]["glossContour"];
        assert_eq!(p["corners"], json!([false, true, false]), "{p}");
        // A preset stays a name.
        let editor = open(&mut app, parent, "bevelEmboss", "glossContour").unwrap();
        let f = &mut app.ui.dialogs.iter_mut().find(|d| d.id == editor).unwrap().fields;
        let (_, cone) = Curve::of_param(&json!("Cone")).unwrap();
        cone.store(f);
        f.insert("name".into(), json!("Cone"));
        crate::dialogs::confirm(&mut app, editor).unwrap();
        assert_eq!(app.ui.dialogs.iter().find(|d| d.id == parent).unwrap().fields["p:bevelEmboss"]["glossContour"], json!("Cone"));
        // Cancelling the dialog closes its editor.
        open(&mut app, parent, "bevelEmboss", "glossContour").unwrap();
        crate::dialogs::cancel(&mut app, parent).unwrap();
        assert!(app.ui.dialogs.is_empty());
    }

    /// New… adds the edited curve to the user's contours; the Layer Style rows' library menu then
    /// deletes one or resets them through the engine.
    #[test]
    fn new_adds_to_the_contour_library_and_the_menu_manages_it() {
        let (mut app, parent) = app_with_styled_layer("bevelEmboss");
        let editor = open(&mut app, parent, "bevelEmboss", "glossContour").unwrap();
        let mut f = app.ui.dialogs.iter().find(|d| d.id == editor).unwrap().fields.clone();
        Curve { points: vec![[0.0, 0.0], [0.4, 0.9], [1.0, 0.3]], corners: vec![false, true, false] }.store(&mut f);
        f.insert("name".into(), json!("Custom"));
        assert_eq!(add_to_library(&mut app, &mut f).unwrap()["name"], "Contour 1");
        assert_eq!(f["name"], "Contour 1");
        f.insert("name".into(), json!("Ridge"));
        add_to_library(&mut app, &mut f).unwrap();
        assert_eq!(app.session.presets.contours.len(), 2);
        let ask = |app: &mut PhotospliceApp, req: Value| {
            app.ui.dialogs.iter_mut().find(|d| d.id == parent).unwrap().fields.insert(LIBRARY.into(), req);
            crate::layer_style::color_picker::take_request(app, parent)
        };
        ask(&mut app, json!({"action": "delete", "name": "Ridge"})).unwrap();
        assert_eq!(app.session.presets.contours.len(), 1);
        assert!(ask(&mut app, json!({"action": "delete", "name": "Nope"})).is_err());
        assert!(ask(&mut app, json!({"action": "sideways"})).is_err());
        ask(&mut app, json!({"action": "reset"})).unwrap();
        assert!(app.session.presets.contours.is_empty());
    }
}
