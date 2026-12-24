//! Warnings with a "Don't show again" box, as Reference shows them: the app's alert in its
//! warning form (the app's name as title, a caution mark beside the message, OK) plus the box;
//! an error alert keeps its own look. A ticked box is stored in `Preferences::dialogs` under the warning's key
//! (`{"skip": true}`), and Preferences › General › Reset All Warning Dialogs
//! (`prefs.resetWarningDialogs`, keys in `prefs::WARNING_DIALOG_KEYS`) brings it back.

use serde_json::{Map, Value, json};

use crate::PhotospliceApp;
use crate::state::DialogKind;

/// The Elliptical Marquee's "No pixels are more than 50% selected" warning.
pub const ELLIPSE_NO_PIXELS: &str = "ellipseMarquee.noPixelsSelected";

/// The dialog field naming the preference key the box sets.
const PREF: &str = "__dontShowPref";
/// The box's state.
const BOX: &str = "dontShow";

/// Whether "Don't show again" was ticked on the warning remembered as `pref`.
pub fn dismissed(app: &PhotospliceApp, pref: &str) -> bool {
    app.session.prefs().dialogs.get(pref).and_then(|v| v.get("skip")).and_then(Value::as_bool) == Some(true)
}

/// Shows `message` with OK and "Don't show again", unless the box was ticked for `pref`. The
/// same warning already up is not opened twice. Returns the dialog id when one is up.
pub fn alert_once(app: &mut PhotospliceApp, message: &str, pref: &str) -> Option<u64> {
    if dismissed(app, pref) {
        return None;
    }
    if let Some(open) = app.ui.dialogs.iter().find(|d| d.kind == DialogKind::Error && d.fields.get(PREF).and_then(Value::as_str) == Some(pref)) {
        return Some(open.id);
    }
    let fields = json!({"message": message, PREF: pref, BOX: false});
    Some(app.ui.open_dialog(DialogKind::Error, fields.as_object().cloned().unwrap_or_default()))
}

/// Is this alert a warning (drawn by [`body`], titled with the app's name)?
pub fn is_warning(fields: &Map<String, Value>) -> bool {
    fields.contains_key(PREF)
}

/// A warning's body: the caution mark and the message (as the rasterize prompt shows its
/// question), then the box.
pub fn body(ui: &mut egui::Ui, fields: &mut Map<String, Value>) {
    let t = crate::theme::Tokens::get(ui.ctx());
    let text = fields.get("message").and_then(Value::as_str).unwrap_or_default().to_owned();
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (r, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
        crate::icons::paint(ui, r, "triangle-alert", 30.0, t.warning);
        ui.add(egui::Label::new(egui::RichText::new(text).color(t.text).size(13.0)).wrap());
    });
    ui.add_space(8.0);
    let mut skip = fields.get(BOX).and_then(Value::as_bool).unwrap_or(false);
    crate::widgets::checkbox(ui, &mut skip, tl!("Don't show again"));
    fields.insert(BOX.into(), json!(skip));
}

/// An alert closed (OK, Escape or the control channel): keep a ticked box.
pub fn closed(app: &mut PhotospliceApp, fields: &Map<String, Value>) {
    let Some(pref) = fields.get(PREF).and_then(Value::as_str) else { return };
    if fields.get(BOX).and_then(Value::as_bool) != Some(true) {
        return;
    }
    app.session.edit_prefs(|prefs| {
        prefs.dialogs.insert(pref.into(), json!({"skip": true}));
    });
    if let Err(error) = crate::prefs_ui::save_preferences(app) {
        app.ui.status = crate::i18n::fmt(tl!("The preference could not be saved: {error}"), &[("error", &error)]);
        app.ui.status_error = true;
    }
}

/// Preferences › General › Reset All Warning Dialogs: at once, as in Reference, whatever the
/// Preferences dialog's OK or Cancel.
pub fn reset_all(app: &mut PhotospliceApp) {
    let result = app.run(photosplice_engine::prefs::RESET_WARNING_DIALOGS, json!({})).and_then(|_| crate::prefs_ui::save_preferences(app));
    match result {
        Ok(()) => {
            app.ui.status = tl!("All warning dialogs will be shown again").into();
            app.ui.status_error = false;
        }
        Err(error) => {
            app.ui.status = error;
            app.ui.status_error = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> PhotospliceApp {
        let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 64, "height": 64})).unwrap();
        app
    }

    fn warnings(app: &PhotospliceApp) -> Vec<&Map<String, Value>> {
        app.ui.dialogs.iter().filter(|d| d.kind == DialogKind::Error && d.fields.contains_key(PREF)).map(|d| &d.fields).collect()
    }

    /// OK with the box ticked silences the warning until Reset All Warning Dialogs.
    #[test]
    fn dont_show_again_is_kept_until_reset() {
        let mut app = app();
        let id = alert_once(&mut app, "careful", ELLIPSE_NO_PIXELS).unwrap();
        assert_eq!(alert_once(&mut app, "careful", ELLIPSE_NO_PIXELS), Some(id), "one at a time");
        crate::dialogs::confirm(&mut app, id).unwrap();
        assert!(!dismissed(&app, ELLIPSE_NO_PIXELS), "OK without the box: shown next time");
        let id = alert_once(&mut app, "careful", ELLIPSE_NO_PIXELS).unwrap();
        app.ui.dialog_mut(id).unwrap().fields.insert(BOX.into(), json!(true));
        crate::dialogs::cancel(&mut app, id).unwrap();
        assert!(dismissed(&app, ELLIPSE_NO_PIXELS), "Escape keeps the ticked box, as OK does");
        assert_eq!(alert_once(&mut app, "careful", ELLIPSE_NO_PIXELS), None);
        assert!(photosplice_engine::prefs::WARNING_DIALOG_KEYS.contains(&ELLIPSE_NO_PIXELS), "the reset knows it");
        reset_all(&mut app);
        assert!(!dismissed(&app, ELLIPSE_NO_PIXELS));
        assert!(alert_once(&mut app, "careful", ELLIPSE_NO_PIXELS).is_some());
    }

    /// An Elliptical Marquee drag that leaves no pixel half selected (here: none at all, dragged
    /// off the canvas) warns, with the box; a scripted `select.rect` stays quiet.
    #[test]
    fn a_tiny_ellipse_drag_warns() {
        use crate::canvas::{ToolEvent, tool_event};
        let mut app = app();
        app.sync_views();
        app.session.execute("select.rect", json!({"x": 10, "y": 10, "width": 1, "height": 1, "ellipse": true})).unwrap();
        assert!(warnings(&app).is_empty(), "scripted: no alert");
        app.ui.tool = crate::state::Tool::EllipseMarquee;
        app.ui.tool_options.anti_alias = true;
        app.ui.tool_options.feather = 0.0;
        let modifiers = egui::Modifiers::NONE;
        tool_event(&mut app, ToolEvent::Down { x: 100.0, y: 100.0, pressure: 1.0 }, modifiers);
        tool_event(&mut app, ToolEvent::Move { x: 130.0, y: 130.0, pressure: 1.0 }, modifiers);
        tool_event(&mut app, ToolEvent::Up { x: 130.0, y: 130.0 }, modifiers);
        let shown = warnings(&app);
        assert_eq!(shown.len(), 1, "the warning is up");
        assert_eq!(shown[0]["message"], "Warning: No pixels are more than 50% selected. The selection edges will not be visible.");
        // A warning, not an error: titled with the app's name; a plain error alert keeps "Error".
        let warning = app.ui.dialogs.iter().find(|d| is_warning(&d.fields)).unwrap();
        assert_eq!(crate::dialogs::title(warning), "PhotoSplice");
        let id = app.ui.open_dialog(DialogKind::Error, json!({"message": "x"}).as_object().cloned().unwrap_or_default());
        assert_eq!(crate::dialogs::title(app.ui.dialogs.iter().find(|d| d.id == id).unwrap()), "Error");
    }
}
