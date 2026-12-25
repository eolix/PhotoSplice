//! JPEG Options: the quality and format File › Save As and Save a Copy ask for before writing a
//! JPEG picked in the save dialog, as Reference's JPEG Options does (Quality 0–12; Baseline
//! ("Standard"), Baseline Optimized, or Progressive in 3, 4 or 5 scans).
//!
//! Reference's quality levels are its own quantisation tables; they are matched here by the
//! standard quality whose tables quantise as coarsely on average, and its chroma subsampling
//! (4:2:0 up to 6, 4:4:4 from 7), so a file comes out about as large and as detailed (temp kit
//! 91, Reference 2027: the tables and sampling factors of a JPEG saved at every level).
//!
//! The save is parked in [`Prompt`] while the modal is up (egui is immediate-mode) and written
//! once answered; Cancel drops it. A save given its path by a script or an action never stops
//! here: it keeps the file's own quality, or takes `jpegOptions` (see [`options_param`]).

use serde_json::{Value, json};

use crate::{ExportSettings, PhotospliceApp};

/// Reference's quality 0–12 as the standard (IJG) quality our encoder takes.
const QUALITY: [u8; 13] = [78, 79, 80, 83, 84, 86, 88, 87, 89, 92, 94, 97, 99];

/// Where the remembered answer is kept in the preferences' dialog settings.
const PREFS_KEY: &str = "jpegOptions";

/// JPEG Options' Format Options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JpegFormat {
    /// Baseline ("Standard").
    Baseline,
    /// Baseline Optimized: Huffman tables built for the image.
    Optimized,
    /// Progressive in this many scans (3–5).
    Progressive(u8),
}

/// An answer to JPEG Options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JpegOptions {
    /// Reference's quality, 0–12.
    pub quality: u8,
    pub format: JpegFormat,
}

impl Default for JpegOptions {
    fn default() -> Self {
        JpegOptions { quality: 8, format: JpegFormat::Baseline }
    }
}

impl JpegOptions {
    /// These options in `settings`: the encoder's quality, chroma subsampling and format.
    pub fn apply(&self, settings: &mut ExportSettings) {
        let q = usize::from(self.quality.min(12));
        settings.jpeg_quality = QUALITY.get(q).copied();
        settings.jpeg_subsampling = Some(q <= 6);
        settings.jpeg_progressive_scans = match self.format {
            JpegFormat::Progressive(n) => Some(n.clamp(3, 5)),
            _ => None,
        };
        settings.jpeg_optimized = self.format == JpegFormat::Optimized;
    }

    /// The level whose encoder quality is nearest `q` (1–100): a file's quality read back.
    pub fn level_of(q: u8) -> u8 {
        let mut best = 0u8;
        for (i, v) in QUALITY.iter().enumerate() {
            if v.abs_diff(q) <= QUALITY[usize::from(best)].abs_diff(q) {
                best = i as u8;
            }
        }
        best
    }

    pub fn to_json(self) -> Value {
        let (format, scans) = match self.format {
            JpegFormat::Baseline => ("baseline", 3),
            JpegFormat::Optimized => ("optimized", 3),
            JpegFormat::Progressive(n) => ("progressive", n),
        };
        json!({"quality": self.quality, "format": format, "scans": scans})
    }
}

/// `jpegOptions` of a command's params: `{"quality": 0–12, "format": "baseline" | "optimized" |
/// "progressive", "scans": 3–5}` (format and scans optional). Absent or null: `None`.
pub fn options_param(params: &Value, cmd: &str) -> Result<Option<JpegOptions>, String> {
    let v = match params.get("jpegOptions") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let bad = |what: &str| format!("{cmd}: `jpegOptions` {what}");
    let o = v.as_object().ok_or_else(|| bad("must be an object"))?;
    if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "quality" | "format" | "scans")) {
        return Err(bad(&format!("has an unknown key `{k}`")));
    }
    let quality = o.get("quality").and_then(Value::as_u64).filter(|q| *q <= 12).ok_or_else(|| bad("needs a `quality` of 0 to 12"))? as u8;
    let scans = match o.get("scans") {
        None => 3,
        Some(s) => s.as_u64().filter(|s| (3..=5).contains(s)).ok_or_else(|| bad("`scans` must be 3, 4 or 5"))? as u8,
    };
    let format = match o.get("format").map(|f| f.as_str()) {
        None | Some(Some("baseline")) => JpegFormat::Baseline,
        Some(Some("optimized")) => JpegFormat::Optimized,
        Some(Some("progressive")) => JpegFormat::Progressive(scans),
        _ => return Err(bad("`format` must be \"baseline\", \"optimized\" or \"progressive\"")),
    };
    Ok(Some(JpegOptions { quality, format }))
}

/// A save waiting on the JPEG Options answer.
pub struct Prompt {
    /// The document that requested the save, even if tabs change while this is open.
    doc: photosplice_doc::DocId,
    /// Where the document goes.
    pub path: String,
    pub options: JpegOptions,
    /// Save a Copy: the document keeps its path and unsaved changes.
    pub copy: bool,
    /// The step the answered save is recorded as (`file.saveAs` or `file.saveACopy`).
    pub record: &'static str,
}

/// `true` when `path` names a JPEG.
pub fn is_jpeg_path(path: &str) -> bool {
    photosplice_engine::file_cmds::extension(path).and_then(|e| photosplice_codecs::from_extension(&e)) == Some(photosplice_codecs::Format::Jpeg)
}

/// The options JPEG Options opens with: the file's own quality when it was a JPEG, else the last
/// answer, else quality 8, Baseline.
fn starting_options(app: &PhotospliceApp) -> JpegOptions {
    let mut o = app.session.prefs().dialogs.get(PREFS_KEY).and_then(|v| options_param(&json!({"jpegOptions": v}), "").ok().flatten()).unwrap_or_default();
    if let Some(q) = app.session.active().and_then(|st| st.save_options.jpeg_quality.or(st.doc.file_encoding.jpeg_quality)) {
        o.quality = JpegOptions::level_of(q);
    }
    o
}

/// Parks a save to `path` behind the prompt. A prompt already waiting is never replaced.
pub fn park(app: &mut PhotospliceApp, path: String, copy: bool, record: &'static str) -> Result<(), String> {
    if app.save_options_open() {
        return Err("Answer the save options before starting another save".into());
    }
    let doc = app.active_doc_id()?;
    let options = starting_options(app);
    app.jpeg_options = Some(Prompt { doc, path, options, copy, record });
    Ok(())
}

/// Writes the document `doc` to `path` with `options` (`copy`: Save a Copy) and records the step.
pub fn write(
    app: &mut PhotospliceApp,
    doc: photosplice_doc::DocId,
    path: String,
    options: JpegOptions,
    copy: bool,
    record: &'static str,
) -> Result<Option<(String, Vec<String>)>, String> {
    let mut settings = app.with_document(doc, |app| Ok(app.save_settings()))?;
    options.apply(&mut settings);
    let step = json!({"path": path, "jpegOptions": options.to_json()});
    let written = app.with_document(doc, |app| app.write_document(path, &settings, copy))?;
    app.session.journal.push((record.into(), step));
    Ok(written)
}

/// JPEG Options' OK: remembers the answer and writes the parked save.
pub fn confirm(app: &mut PhotospliceApp, ctx: &egui::Context) {
    let Some(p) = app.jpeg_options.take() else { return };
    app.session.prefs.edit(|prefs| {
        prefs.dialogs.insert(PREFS_KEY.into(), p.options.to_json());
    });
    match write(app, p.doc, p.path, p.options, p.copy, p.record) {
        Err(e) => {
            app.ui.status = crate::i18n::fmt(tl!("Save failed: {error}"), &[("error", &e)]);
            app.ui.status_error = true;
        }
        Ok(Some(_)) if !p.copy => crate::discard_ui::saved_document(app, ctx, p.doc),
        // A background save releases the close prompt when it finishes (`jobs_ui`).
        Ok(_) => {}
    }
}

pub fn show(app: &mut PhotospliceApp, ctx: &egui::Context) {
    let Some(p) = &mut app.jpeg_options else { return };
    let (mut ok, mut cancel) = (false, false);
    let mut o = p.options;
    let modal = egui::Modal::new(egui::Id::new("jpeg-options")).show(ctx, |ui| {
        ui.set_max_width(360.0);
        ui.label(egui::RichText::new(tl!("JPEG Options")).font(crate::theme::semibold(15.0)));
        ui.add_space(4.0);
        crate::widgets::hairline(ui);
        ui.add_space(8.0);
        crate::widgets::section_label(ui, tl!("Image Options"));
        ui.horizontal(|ui| {
            ui.label(tl!("Quality"));
            let mut q = f32::from(o.quality);
            crate::widgets::value_field(ui, &mut q, 0.0..=12.0, "", 48.0);
            o.quality = q.round().clamp(0.0, 12.0) as u8;
            // Reference's named levels: Low 0–4, Medium 5–7, High 8–9, Maximum 10–12.
            let named = match o.quality {
                0..=4 => 3u8,
                5..=7 => 6,
                8..=9 => 8,
                _ => 10,
            };
            let mut pick = named;
            let opts = [(3u8, "Low"), (6, "Medium"), (8, "High"), (10, "Maximum")];
            if crate::widgets::dropdown(ui, "jpeg-quality-name", &mut pick, &opts, 110.0) && pick != named {
                o.quality = pick;
            }
        });
        let mut q = f32::from(o.quality);
        if ui.add(egui::Slider::new(&mut q, 0.0..=12.0).step_by(1.0).show_value(false)).changed() {
            o.quality = q.round().clamp(0.0, 12.0) as u8;
        }
        ui.add_space(8.0);
        crate::widgets::section_label(ui, tl!("Format Options"));
        let mut kind = match o.format {
            JpegFormat::Baseline => 0,
            JpegFormat::Optimized => 1,
            JpegFormat::Progressive(_) => 2,
        };
        ui.radio_value(&mut kind, 0, tl!("Baseline (\"Standard\")"));
        ui.radio_value(&mut kind, 1, tl!("Baseline Optimized"));
        let mut scans = match o.format {
            JpegFormat::Progressive(n) => n,
            _ => 3,
        };
        ui.horizontal(|ui| {
            ui.radio_value(&mut kind, 2, tl!("Progressive"));
            ui.add_enabled_ui(kind == 2, |ui| {
                ui.label(tl!("Scans"));
                let opts = [(3u8, "3"), (4, "4"), (5, "5")];
                crate::widgets::dropdown_literal(ui, "jpeg-scans", &mut scans, &opts, 56.0);
            });
        });
        o.format = match kind {
            0 => JpegFormat::Baseline,
            1 => JpegFormat::Optimized,
            _ => JpegFormat::Progressive(scans),
        };
        ui.add_space(12.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ok = crate::widgets::primary_button(ui, tl!("OK"), 84.0).clicked();
            cancel = crate::widgets::secondary_button(ui, tl!("Cancel"), 84.0).clicked();
        });
    });
    cancel |= modal.should_close();
    p.options = o;
    if ok || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
        confirm(app, ctx);
    } else if cancel {
        app.jpeg_options = None;
        app.ui.status = tl!("Save cancelled").into();
        app.ui.status_error = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_names() {
        assert!(is_jpeg_path("a.jpg"));
        assert!(is_jpeg_path("dir/a.JPEG"));
        assert!(!is_jpeg_path("a.jpg.psd"));
        assert!(!is_jpeg_path("a.png"));
    }

    /// Quality levels map to the measured encoder qualities, with 4:2:0 up to 6 and 4:4:4 from 7;
    /// a file's quality reads back as its nearest level.
    #[test]
    fn levels_map_to_encoder_settings() {
        let mut s = ExportSettings::default();
        JpegOptions { quality: 6, format: JpegFormat::Optimized }.apply(&mut s);
        assert_eq!((s.jpeg_quality, s.jpeg_subsampling, s.jpeg_progressive_scans, s.jpeg_optimized), (Some(88), Some(true), None, true));
        JpegOptions { quality: 12, format: JpegFormat::Progressive(5) }.apply(&mut s);
        assert_eq!((s.jpeg_quality, s.jpeg_subsampling, s.jpeg_progressive_scans, s.jpeg_optimized), (Some(99), Some(false), Some(5), false));
        for (q, level) in [(99, 12), (89, 8), (78, 0), (1, 0), (100, 12), (90, 8)] {
            assert_eq!(JpegOptions::level_of(q), level, "q {q}");
        }
    }

    fn app() -> PhotospliceApp {
        let mut app = PhotospliceApp::new(photosplice_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({"width": 24, "height": 16})).unwrap();
        app
    }

    /// A script's Save As with `jpegOptions` writes that JPEG without a prompt (Progressive in
    /// 4 scans, 4:4:4 at quality 12) and records the answer with the step.
    #[test]
    fn a_scripted_save_writes_the_options_and_records_them() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut app = app();
        let out = Rc::new(RefCell::new(Vec::new()));
        let sink = out.clone();
        app.services.export = Some(Box::new(move |doc, path, settings: &ExportSettings| {
            let r = photosplice_io::export(doc, path, &settings.io_options()).map_err(|e| e.to_string())?;
            *sink.borrow_mut() = r.bytes.clone();
            Ok((r.bytes, r.warnings))
        }));
        app.services.write = Some(Box::new(|_, _| Ok(())));
        let path_s = "options.jpg".to_string();
        let opts = json!({"quality": 12, "format": "progressive", "scans": 4});
        crate::menus::invoke(&mut app, &egui::Context::default(), "file.saveAs", json!({"path": path_s, "jpegOptions": opts})).unwrap();
        assert!(app.jpeg_options.is_none(), "scripts never prompt");
        let b = out.borrow().clone();
        let sof = b.windows(2).position(|w| w == [0xFF, 0xC2]).expect("a progressive frame");
        // Every component sampled 1 × 1 (4:4:4) from quality 7 up.
        let n = usize::from(b[sof + 9]);
        assert!((0..n).all(|c| b[sof + 11 + 3 * c] == 0x11), "{:x?}", &b[sof..sof + 10 + 3 * n]);
        let (cmd, step) = app.session.journal.last().unwrap();
        assert_eq!((cmd.as_str(), &step["jpegOptions"]), ("file.saveAs", &opts));
        // A bad answer is refused before anything is written.
        out.borrow_mut().clear();
        assert!(crate::menus::invoke(&mut app, &egui::Context::default(), "file.saveAs", json!({"path": path_s, "jpegOptions": {"quality": 20}})).is_err());
        assert!(out.borrow().is_empty());
    }

    /// The prompt starts at the document's own JPEG quality, and a second save waits for it.
    #[test]
    fn the_prompt_starts_at_the_files_quality_and_blocks_another_save() {
        let mut app = app();
        app.session.active_mut().unwrap().save_options.jpeg_quality = Some(97);
        park(&mut app, "x.jpg".into(), false, "file.saveAs").unwrap();
        assert_eq!(app.jpeg_options.as_ref().map(|p| p.options.quality), Some(11));
        assert!(park(&mut app, "y.jpg".into(), false, "file.saveAs").is_err());
        assert!(app.save_options_open());
    }

    #[test]
    fn options_params() {
        let p = |v: Value| options_param(&json!({"jpegOptions": v}), "file.saveAs");
        assert_eq!(options_param(&json!({}), "x"), Ok(None));
        assert_eq!(p(Value::Null), Ok(None));
        assert_eq!(p(json!({"quality": 10})), Ok(Some(JpegOptions { quality: 10, format: JpegFormat::Baseline })));
        assert_eq!(p(json!({"quality": 3, "format": "progressive", "scans": 5})), Ok(Some(JpegOptions { quality: 3, format: JpegFormat::Progressive(5) })));
        for bad in [
            json!(7),
            json!({}),
            json!({"quality": 13}),
            json!({"quality": 5, "format": "fancy"}),
            json!({"quality": 5, "scans": 9}),
            json!({"quality": 5, "extra": 1}),
            json!({"quality": -1}),
        ] {
            assert!(p(bad.clone()).is_err(), "{bad}");
        }
        let o = JpegOptions { quality: 4, format: JpegFormat::Progressive(4) };
        assert_eq!(p(o.to_json()), Ok(Some(o)));
    }
}
