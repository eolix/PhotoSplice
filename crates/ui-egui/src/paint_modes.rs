//! The painting tools' Mode lists, with Reference's painting-only modes: Behind (paint beneath the
//! layer's pixels, so only its transparency takes paint) and Clear (paint transparency). They sit
//! right after Dissolve: the Brush, Pencil and Paint Bucket list both; the Clone and Pattern Stamps,
//! the History Brush and the Classic gradient list Behind only.
//!
//! Both change only transparency, so Reference greys them where the target has none: no open
//! document, the Background, locked transparency (on the layer or an enclosing group), a layer mask,
//! an alpha channel and the Quick Mask; the Brush's and Pencil's in a 32-bit RGB document too. A
//! chosen mode the target greys is kept, but the options bar shows Normal and the tool paints Normal
//! until a target takes it again (Reference's measured Pencil and Paint Bucket).

use photosplice_color::BlendMode;
use serde_json::{Value, json};

use crate::PhotospliceApp;
use crate::state::Tool;

/// One row of a painting tool's Mode list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintMode {
    Blend(BlendMode),
    Behind,
    Clear,
}

impl PaintMode {
    /// The row's English label (translated when drawn).
    pub fn label(self) -> &'static str {
        match self {
            PaintMode::Blend(m) => m.label(),
            PaintMode::Behind => "Behind",
            PaintMode::Clear => "Clear",
        }
    }

    /// The `"mode"` word the painting commands take: a blend mode's key, `behind` or `clear`.
    pub fn word(self) -> String {
        match self {
            PaintMode::Blend(m) => blend_key(m),
            PaintMode::Behind => "behind".into(),
            PaintMode::Clear => "clear".into(),
        }
    }

    /// The mode a [`Self::word`] names (any case); `None` for an unknown word.
    pub fn from_word(word: &str) -> Option<Self> {
        if word.eq_ignore_ascii_case("behind") {
            Some(PaintMode::Behind)
        } else if word.eq_ignore_ascii_case("clear") {
            Some(PaintMode::Clear)
        } else {
            photosplice_engine::commands::blend_from_str(word).filter(|m| *m != BlendMode::PassThrough).map(PaintMode::Blend)
        }
    }
}

const NORMAL: PaintMode = PaintMode::Blend(BlendMode::Normal);

/// A blend mode's command key ("normal", "colorBurn"…).
fn blend_key(m: BlendMode) -> String {
    let s = format!("{m:?}");
    let mut c = s.chars();
    c.next().map(|f| f.to_ascii_lowercase().to_string() + c.as_str()).unwrap_or_default()
}

/// Does `tool`'s Mode list have Behind? The Gradient's only in Classic mode (a live Gradient fill
/// layer has no pixels to paint beneath).
pub fn lists_behind(app: &PhotospliceApp, tool: Tool) -> bool {
    match tool {
        Tool::Brush | Tool::Pencil | Tool::CloneStamp | Tool::PatternStamp | Tool::HistoryBrush | Tool::PaintBucket => true,
        Tool::Gradient => app.ui.tool_options.gradient_classic,
        _ => false,
    }
}

/// Does `tool`'s Mode list have Clear?
pub fn lists_clear(tool: Tool) -> bool {
    matches!(tool, Tool::Brush | Tool::Pencil | Tool::PaintBucket)
}

/// `tool`'s Mode list in its options bar's order: the layer blend modes, with Behind and Clear
/// after Dissolve where the tool has them.
pub fn choices(app: &PhotospliceApp, tool: Tool) -> Vec<(PaintMode, &'static str)> {
    let mut out: Vec<(PaintMode, &'static str)> = Vec::new();
    for m in BlendMode::LAYER_MODES {
        out.push((PaintMode::Blend(m), m.label()));
        if m == BlendMode::Dissolve {
            if lists_behind(app, tool) {
                out.push((PaintMode::Behind, "Behind"));
            }
            if lists_clear(tool) {
                out.push((PaintMode::Clear, "Clear"));
            }
        }
    }
    out
}

/// Can the active target take Behind and Clear with `tool`? See the module comment.
pub fn transparency_ok(app: &PhotospliceApp, tool: Tool) -> bool {
    let Some(st) = app.session.active() else { return false };
    if crate::canvas::paint_target(app) != json!("pixels") {
        return false;
    }
    // Measured on the Brush's and Pencil's lists (they lose Behind and Clear in RGB 32-bit).
    if matches!(tool, Tool::Brush | Tool::Pencil) && st.doc.mode == photosplice_color::ColorMode::Rgb && st.doc.depth == photosplice_color::SampleType::F32 {
        return false;
    }
    layer_has_transparency(app)
}

/// Does the active layer have pixels whose transparency can change (not the Background, not locked
/// transparency on it or an enclosing group, not a layer without alpha)? Edit › Fill's and Edit ›
/// Stroke's Behind and Clear need it.
pub fn layer_has_transparency(app: &PhotospliceApp) -> bool {
    let Some(st) = app.session.active() else { return false };
    let Some(id) = st.active_layer else { return false };
    let Some(layer) = st.doc.layer(id) else { return false };
    layer.surface().is_some_and(|s| s.format().alpha) && !st.doc.effective_locks(id).transparency
}

/// The rows `tool`'s list greys for the active target.
pub fn disabled(app: &PhotospliceApp, tool: Tool) -> Vec<PaintMode> {
    if transparency_ok(app, tool) { Vec::new() } else { vec![PaintMode::Behind, PaintMode::Clear] }
}

/// `tool`'s chosen mode as stored: Behind in the tool's own brush, Clear in the tool options (it
/// erases with the brush). A brush-based tool's brush is the session's while the tool is active.
pub fn stored(app: &PhotospliceApp, tool: Tool) -> PaintMode {
    let o = &app.ui.tool_options;
    let brush = &app.session.tools.brush;
    let painting = |clear: bool| {
        if clear {
            PaintMode::Clear
        } else if brush.behind {
            PaintMode::Behind
        } else {
            PaintMode::Blend(brush.mode)
        }
    };
    match tool {
        Tool::Brush => painting(o.brush_clear),
        Tool::Pencil => painting(o.pencil_clear),
        Tool::CloneStamp | Tool::PatternStamp | Tool::HistoryBrush => painting(false),
        Tool::PaintBucket => PaintMode::from_word(&o.bucket_mode).unwrap_or(NORMAL),
        Tool::Gradient if o.gradient_behind && o.gradient_classic => PaintMode::Behind,
        Tool::Gradient => PaintMode::Blend(o.gradient_blend_mode),
        _ => PaintMode::Blend(brush.mode),
    }
}

/// The mode the options bar shows and the tool paints: the stored one, or Normal where the target
/// greys it (or the list doesn't have it).
pub fn shown(app: &PhotospliceApp, tool: Tool) -> PaintMode {
    effective(app, tool, stored(app, tool))
}

fn effective(app: &PhotospliceApp, tool: Tool, mode: PaintMode) -> PaintMode {
    let listed = match mode {
        PaintMode::Behind => lists_behind(app, tool),
        PaintMode::Clear => lists_clear(tool),
        PaintMode::Blend(_) => return mode,
    };
    if listed && transparency_ok(app, tool) { mode } else { NORMAL }
}

/// The `"mode"` a stroke or click of `tool` sends: what [`shown`] says.
pub fn param(app: &PhotospliceApp, tool: Tool) -> Value {
    json!(shown(app, tool).word())
}

/// `mode` stored in `brush` and the tool's Clear flag (`clear`; `None` for a tool without Clear).
/// Behind names no blend, so the brush's mode reads Normal while it is on; Clear keeps the brush's
/// blend mode for when another row is picked.
pub fn store_in_brush(brush: &mut photosplice_engine::BrushSettings, clear: Option<&mut bool>, mode: PaintMode) {
    let is_clear = mode == PaintMode::Clear;
    if let Some(c) = clear {
        *c = is_clear;
    }
    match mode {
        PaintMode::Blend(m) => {
            brush.mode = m;
            brush.behind = false;
        }
        PaintMode::Behind => {
            brush.mode = BlendMode::Normal;
            brush.behind = true;
        }
        PaintMode::Clear => brush.behind = false,
    }
}

/// Stores `mode` as `tool`'s choice, through the engine for a brush-based tool (`tools.setBrush`,
/// one journal entry, as the dropdown's pick) and in the tool options otherwise. A row the tool's
/// list doesn't have is ignored.
pub fn set(app: &mut PhotospliceApp, tool: Tool, mode: PaintMode) {
    if !choices(app, tool).iter().any(|(m, _)| *m == mode) {
        return;
    }
    match tool {
        Tool::PaintBucket => app.ui.tool_options.bucket_mode = mode.word(),
        Tool::Gradient => {
            let before = app.ui.tool_options.clone();
            match mode {
                PaintMode::Blend(m) => {
                    app.ui.tool_options.gradient_blend_mode = m;
                    app.ui.tool_options.gradient_behind = false;
                }
                _ => app.ui.tool_options.gradient_behind = true,
            }
            // Live mode: a selected gradient fill layer follows, as with the dropdown.
            crate::gradient_ui::options_changed(app, &before);
        }
        _ => {
            crate::paint_mouse::sync_tool_brush(app);
            let mut brush = app.session.tools.brush.clone();
            let o = &mut app.ui.tool_options;
            let clear = match tool {
                Tool::Brush => Some(&mut o.brush_clear),
                Tool::Pencil => Some(&mut o.pencil_clear),
                _ => None,
            };
            store_in_brush(&mut brush, clear, mode);
            let b = &app.session.tools.brush;
            if (brush.mode, brush.behind) != (b.mode, b.behind)
                && let Ok(m) = serde_json::to_value(brush.mode)
            {
                let _ = app.run("tools.setBrush", json!({ "brush": { "mode": m, "behind": brush.behind } }));
            }
        }
    }
}

/// What a Mode dropdown needs from the app, worked out before it borrows the tool's options.
pub struct Modes {
    pub choices: Vec<(PaintMode, &'static str)>,
    pub disabled: Vec<PaintMode>,
    /// The row the target turns the stored mode into (Normal for a greyed Behind or Clear).
    shown: PaintMode,
    stored: PaintMode,
}

impl Modes {
    pub fn of(app: &PhotospliceApp, tool: Tool) -> Self {
        Self { choices: choices(app, tool), disabled: disabled(app, tool), shown: shown(app, tool), stored: stored(app, tool) }
    }

    /// The Mode dropdown over these rows, showing `held` instead while a key holds a mode (the
    /// Brush's `~` Clear). The wheel over it steps the mode, passing greyed rows, as over the Layers
    /// panel's (#2061). Returns the row picked, if any.
    pub fn dropdown(&self, ui: &mut egui::Ui, id: &str, held: Option<PaintMode>) -> Option<PaintMode> {
        let mut mode = held.unwrap_or(self.shown);
        let before = mode;
        let picked = crate::widgets::dropdown_wheel_greyed(ui, id, &mut mode, &self.choices, &self.disabled, 96.0);
        // Picking the row already shown keeps what is stored (a greyed Behind stays chosen).
        (!picked.is_empty() && (mode != before || held.is_some())).then_some(mode)
    }

    /// The stored mode.
    pub fn stored(&self) -> PaintMode {
        self.stored
    }
}

/// The ⇧+ / ⇧− step of `tool`'s mode through its list, wrapping at either end and passing the rows
/// the target greys (Reference). `None` for a tool without a painting Mode list.
pub fn stepped(app: &PhotospliceApp, tool: Tool, step: i32) -> Option<PaintMode> {
    let disabled = disabled(app, tool);
    let rows: Vec<PaintMode> = choices(app, tool).into_iter().map(|(m, _)| m).filter(|m| !disabled.contains(m)).collect();
    let n = i32::try_from(rows.len()).ok().filter(|n| *n > 0)?;
    let at = rows.iter().position(|m| *m == shown(app, tool)).and_then(|i| i32::try_from(i).ok());
    let next = match at {
        Some(i) => (i + step).rem_euclid(n),
        None if step > 0 => 0,
        None => n - 1,
    };
    rows.get(usize::try_from(next).ok()?).copied()
}

/// Tools whose Mode list this module draws and steps.
pub fn has_list(tool: Tool) -> bool {
    matches!(tool, Tool::Brush | Tool::Pencil | Tool::CloneStamp | Tool::PatternStamp | Tool::HistoryBrush | Tool::PaintBucket | Tool::Gradient)
}

/// ⇧⌥Q picks Behind and ⇧⌥R picks Clear on the tools that list them, where the target takes them
/// (Reference's painting-mode keys). Returns whether `mode` was picked.
pub fn pick_key(app: &mut PhotospliceApp, mode: PaintMode) -> bool {
    let tool = app.ui.tool;
    if !has_list(tool) || !choices(app, tool).iter().any(|(m, _)| *m == mode) || disabled(app, tool).contains(&mode) {
        return false;
    }
    set(app, tool, mode);
    stored(app, tool) == mode
}

#[cfg(test)]
#[path = "paint_modes_tests.rs"]
mod tests;
