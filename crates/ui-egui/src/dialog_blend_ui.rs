//! Blending controls shared by Edit › Fill and Edit › Stroke.
//!
//! Both commands support the same layer blend modes, opacity and transparency lock.
//! Keeping one widget and validation implementation prevents their options diverging.

use egui::{Align2, Sense, pos2, vec2};
use serde_json::{Map, Value, json};

use crate::theme::Tokens;

/// Validate a persisted blending choice before restoring it from Preferences.
pub fn valid(key: &str, v: &Value) -> bool {
    match key {
        "mode" => v.as_str().and_then(crate::paint_modes::PaintMode::from_word).is_some(),
        "opacity" => v.as_f64().is_some_and(|o| o.is_finite() && (0.0..=100.0).contains(&o)),
        "preserveTransparency" => v.is_boolean(),
        _ => false,
    }
}

/// UI for the identical Blending section of Fill and Stroke. The Mode list has Reference's
/// painting-only Behind and Clear after Dissolve, greyed unless the layer has transparency they can
/// change (`transparency`); while one is chosen, Preserve Transparency is greyed and not sent
/// ([`params_mode`]).
pub fn body(ui: &mut egui::Ui, fields: &mut Map<String, Value>, prefix: &str, transparency: bool) {
    use crate::paint_modes::PaintMode;
    ui.add_space(4.0);
    crate::widgets::section_label(ui, tl!("Blending"));
    crate::widgets::hairline(ui);
    let stored = fields.get("mode").and_then(Value::as_str).and_then(PaintMode::from_word).unwrap_or(PaintMode::Blend(photosplice_color::BlendMode::Normal));
    // A remembered Behind or Clear the layer can't take reads Normal (Reference greys them).
    let mut mode = if painting(stored) && !transparency { PaintMode::Blend(photosplice_color::BlendMode::Normal) } else { stored };
    if mode != stored {
        fields.insert("mode".into(), json!(mode.word()));
    }
    ui.horizontal(|ui| {
        label(ui, tl!("Mode:"));
        let mut opts: Vec<(PaintMode, &str)> = Vec::new();
        for m in photosplice_color::BlendMode::LAYER_MODES {
            opts.push((PaintMode::Blend(m), m.label()));
            if m == photosplice_color::BlendMode::Dissolve {
                opts.extend([(PaintMode::Behind, "Behind"), (PaintMode::Clear, "Clear")]);
            }
        }
        let disabled: &[PaintMode] = if transparency { &[] } else { &[PaintMode::Behind, PaintMode::Clear] };
        if crate::widgets::dropdown_greyed(ui, &format!("{prefix}-mode"), &mut mode, &opts, disabled, 170.0) {
            fields.insert("mode".into(), json!(mode.word()));
        }
    });
    ui.horizontal(|ui| {
        label(ui, tl!("Opacity:"));
        let mut opacity = fields.get("opacity").and_then(Value::as_f64).unwrap_or(100.0) as f32;
        if crate::widgets::value_field(ui, &mut opacity, 0.0..=100.0, "%", 70.0).changed() {
            fields.insert("opacity".into(), json!(opacity.round()));
        }
    });
    ui.horizontal(|ui| {
        label(ui, "");
        let mut preserve = fields.get("preserveTransparency").and_then(Value::as_bool).unwrap_or(false);
        // Behind and Clear change only the transparency: there is none to preserve.
        let free = !painting(mode);
        if ui.add_enabled_ui(free, |ui| crate::widgets::checkbox(ui, &mut preserve, tl!("Preserve Transparency"))).inner.changed() {
            fields.insert("preserveTransparency".into(), json!(preserve));
        }
    });
}

/// Is `mode` Behind or Clear?
fn painting(mode: crate::paint_modes::PaintMode) -> bool {
    matches!(mode, crate::paint_modes::PaintMode::Behind | crate::paint_modes::PaintMode::Clear)
}

/// `p` without Preserve Transparency while the Mode is Behind or Clear: the greyed box keeps its
/// value in the dialog only.
pub fn params_mode(p: &mut Value) {
    let behind_or_clear = p.get("mode").and_then(Value::as_str).and_then(crate::paint_modes::PaintMode::from_word).is_some_and(painting);
    if behind_or_clear && let Some(o) = p.as_object_mut() {
        o.remove("preserveTransparency");
    }
}

fn label(ui: &mut egui::Ui, text: &str) {
    let t = Tokens::get(ui.ctx());
    let (r, _) = ui.allocate_exact_size(vec2(112.0, 22.0), Sense::hover());
    ui.painter().text(pos2(r.right() - 6.0, r.center().y), Align2::RIGHT_CENTER, text, egui::FontId::proportional(12.0), t.text_dim);
}
