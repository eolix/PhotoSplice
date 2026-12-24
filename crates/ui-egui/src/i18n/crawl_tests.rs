//! The translation crawl: every screen the app shows from its menus and tools, drawn in a
//! translated UI, recording each string the UI asks to translate ([`super::record_lookups`]) and
//! every string it paints. Every catalogue must then have each looked-up string, and no painted
//! string may be English text a catalogue translates (text drawn without asking for its
//! translation, like the tool flyout's names were).
//!
//! Strings looked up only through a variable (`tl!(tool.label())`, a widget's label) are what the
//! literal scan (`every_tl_literal_is_translated`) can't see; this sees them as they are drawn.

use std::collections::{BTreeMap, BTreeSet};

use egui_kittest::Harness;
use serde_json::{Value, json};

use super::{LANGUAGES, Lang};
use crate::PhotospliceApp;
use crate::state::Tool;

/// Menu items the crawl leaves alone: they print, reveal files in the system file manager, open
/// web pages or browse for scripts on disk.
fn skipped(id: &str) -> bool {
    id.starts_with("help.") || matches!(id, "file.print" | "file.printOneCopy" | "view.printSize" | "layer.smartObjects.revealInFinder" | "file.scripts.browse")
}

/// Strings that stay as written in every language: PhotoSplice's theme names, colour profile and
/// standard names, file formats, export and device presets, key names and units.
const KEEP_AS_IS: &[&str] = &[
    "Midnight", "Anthracite", "Slate", "Pearl", "Aubergine", "Ocean",
    // Colour profiles and standards.
    "ACES CG Linear (Academy Color Encoding System AP1)", "Adobe RGB (1998)-compatible (PhotoSplice)", "CMYK",
    "Coated FOGRA27 (ISO 12647-2:2004)", "Coated FOGRA39 (ISO 12647-2:2004)", "Coated GRACoL 2006 (ISO 12647-2:2004)",
    "Dot Gain 20%-compatible (gamma 1.732, PhotoSplice)", "Generic CMYK Profile", "Generic Gray Gamma 2.2 Profile",
    "Generic Gray Profile", "Generic RGB Profile", "Gray Gamma 2.2 (PhotoSplice)", "Japan Color 2001 Coated",
    "Japan Color 2001 Uncoated", "Japan Color 2002 Newspaper", "Japan Color 2003 Web Coated", "Japan Web Coated (Ad)",
    "Lab-d50", "Linear sRGB (PhotoSplice)", "ProPhoto RGB-compatible (ROMM primaries, PhotoSplice)",
    "ROMM RGB: ISO 22028-2:2013", "Rec. ITU-R BT.2020 (PhotoSplice)", "Rec. ITU-R BT.2020-1", "Rec. ITU-R BT.709-5",
    "SMPTE RP 431-2-2007 DCI (P3)", "U.S. Sheetfed Coated v2", "U.S. Sheetfed Uncoated v2", "U.S. Web Coated (SWOP) v2",
    "U.S. Web Uncoated v2", "US Newsprint (SNAP 2007)", "Uncoated FOGRA29 (ISO 12647-2:2004)",
    "Web Coated FOGRA28 (ISO 12647-2:2004)", "Web Coated SWOP 2006 Grade 3 Paper", "Web Coated SWOP 2006 Grade 5 Paper",
    "dot-gain-15-compat", "image P3", "sGray (sRGB tone curve, PhotoSplice)",
    // File formats and export presets.
    "Bmp", "GIF", "GIF 128 Dithered", "GIF 128 No Dither", "GIF 32 Dithered", "GIF 32 No Dither", "GIF 64 Dithered",
    "GIF 64 No Dither", "GIF Restrictive", "ICO", "JPEG", "JPEG High", "JPEG Low", "JPEG Medium", "JPG", "OpenEXR", "PDF",
    "PNG", "PNG-24", "PNG-8", "PNG-8 128 Dithered", "PSB", "Psd", "TGA", "TIFF", "Tiff", "WBMP", "WebP",
    // Document size and device presets.
    "DCI 4K", "HDTV 1080p", "HDTV 720p", "Instagram Post", "LG TV SSCR2", "P2 Pro-L", "P2 Pro-R", "SAMSUNG", "UHD 4K",
    "UHD 8K", "Web 1280", "Web 1366", "Web 1920", "iPad Pro 12.9", "iPhone 14", "iPhone 14 Pro Max",
    // Keys, units and codes.
    "Tab", "CtrlTab", "Ctrl⇧Tab", "⇧Tab", "⌘Backspace", "⌘Space", "⌘⇧Backspace", "⌘⌥Backspace", "⌥Backspace", "⌥Space",
    "⌥⇧Backspace", "Cm", "Hex", "px/cm", "px/in",
];

/// Painted names that are a document's content, not the UI's: layer and document names, and the
/// names of the bundled presets (swatch, shape and brush groups, tool presets).
const CONTENT: &[&str] =
    &["Background", "Untitled", "Layer 1", "Arrows", "Symbols", "Reds", "Greens", "Blues", "Dark", "General", "Radial Gradient"];

/// A fresh app with a document (a pixel layer over the Background), its UI in `lang`.
fn fresh(lang: &str) -> PhotospliceApp {
    let mut s = photosplice_engine::Session::new();
    s.execute("file.new", json!({"width": 64, "height": 48})).ok();
    s.execute("layer.new.layer", json!({})).ok();
    let mut app = PhotospliceApp::new(s, crate::Services::default());
    let _ = app.run("prefs.set", json!({"path": "interface.language", "value": lang}));
    app
}

fn painted(shape: &egui::Shape, out: &mut BTreeSet<String>) {
    match shape {
        egui::Shape::Text(t) => {
            out.insert(t.galley.text().to_string());
        }
        egui::Shape::Vec(v) => v.iter().for_each(|s| painted(s, out)),
        _ => {}
    }
}

/// Draws `steps` frames, adding what they paint to `seen`.
fn draw(h: &mut Harness<'static, PhotospliceApp>, steps: usize, seen: &mut BTreeSet<String>) {
    for _ in 0..steps {
        h.step();
        for c in &h.output().shapes {
            painted(&c.shape, seen);
        }
    }
}

/// Is `s` English text a person reads: letters (not a number, a unit or a placeholder), none of
/// them beyond Latin (those are translations looked up again, or a language's own name)?
fn is_text(s: &str) -> bool {
    s.chars().filter(|c| c.is_alphabetic()).count() >= 2
        && !s.chars().any(|c| c.is_alphabetic() && u32::from(c) > 0x24F)
        && !LANGUAGES.iter().any(|l| l.name == s)
}

/// A harness drawing a fresh app in `lang`.
fn harness(lang: &'static str) -> Harness<'static, PhotospliceApp> {
    Harness::builder().with_size(egui::vec2(1440.0, 1000.0)).with_max_steps(16).build_eframe(move |cc| {
        PhotospliceApp::setup_context(&cc.egui_ctx, Default::default());
        fresh(lang)
    })
}

/// One screen of the crawl: `setup` on a fresh app, then a few frames. A screen that panics (a
/// debug assertion) is recorded in `broken` and the crawl goes on with a new harness.
fn screen(
    h: &mut Harness<'static, PhotospliceApp>,
    name: &str,
    setup: impl FnOnce(&mut PhotospliceApp, &egui::Context),
    shown: &mut BTreeMap<String, String>,
    broken: &mut Vec<String>,
) {
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        *h.state_mut() = fresh("zh-cn");
        let ctx = h.ctx.clone();
        setup(h.state_mut(), &ctx);
        let mut seen = BTreeSet::new();
        draw(h, 3, &mut seen);
        seen
    }));
    match run {
        Ok(seen) => {
            for s in seen {
                shown.entry(s).or_insert_with(|| name.to_string());
            }
        }
        Err(e) => {
            let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            broken.push(format!("{name}: {}", why.lines().next().unwrap_or("")));
            *h = harness("zh-cn");
        }
    }
}

#[test]
#[ignore = "translation crawl: run with --ignored (draws every menu item's screen)"]
fn every_string_the_ui_shows_is_translated() {
    let zh = "zh-cn";
    let mut h = harness(zh);
    // Each painted string and the first screen that painted it.
    let (mut shown, mut broken) = (BTreeMap::new(), Vec::new());
    super::record_lookups(true);
    // Every tool: its options bar, cursor and panels.
    for tool in Tool::ALL {
        screen(&mut h, &format!("{tool:?}"), |app, _| app.ui.tool = tool, &mut shown, &mut broken);
    }
    // Every menu item, each from a fresh app: the dialog, panel or modal it opens.
    let mut ids: Vec<&str> = crate::menu_catalog::CATALOG.iter().map(|e| e.3).collect();
    ids.extend(crate::menus::UI_COMMANDS.iter().map(|c| c.0));
    ids.sort_unstable();
    ids.dedup();
    for id in ids.into_iter().filter(|id| !skipped(id)) {
        screen(
            &mut h,
            id,
            |app, ctx| {
                let _ = crate::menus::invoke(app, ctx, id, Value::Null);
            },
            &mut shown,
            &mut broken,
        );
    }
    let asked = super::record_lookups(false).unwrap_or_default();

    // A generated readout, not a catalogue string.
    let asked: Vec<&String> = asked.iter().filter(|s| is_text(s) && !KEEP_AS_IS.contains(&s.as_str()) && !CONTENT.contains(&s.as_str()) && !s.contains(" = ")).collect();
    let mut missing: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for l in LANGUAGES.iter().filter(|l| l.complete_menus) {
        let cat = l.catalog();
        let m: Vec<&str> = asked.iter().filter(|s| cat.plain(s).is_none()).map(|s| s.as_str()).collect();
        if !m.is_empty() {
            missing.insert(l.code, m);
        }
    }
    // Painted in the Chinese UI but English: text drawn without asking for its translation.
    let zh = Lang::from_code(zh).expect("zh-cn registered");
    let english: Vec<String> =
        shown
            .iter()
            .filter(|(s, _)| is_text(s) && !CONTENT.contains(&s.as_str()) && super::has(zh, s) && super::tr(zh, s) != s.as_str())
            .map(|(s, at)| format!("{s}  (on {at})"))
            .collect();
    if let Ok(path) = std::env::var("PHOTOSPLICE_CRAWL_REPORT") {
        let report = json!({"asked": asked.len(), "missing": missing, "drawnInEnglish": english, "broken": broken});
        std::fs::write(path, serde_json::to_string_pretty(&report).unwrap_or_default()).ok();
    }
    assert!(asked.len() > 1000, "the crawl asked for only {} strings", asked.len());
    assert!(english.is_empty(), "drawn in English though translated: {english:#?}");
    assert!(missing.is_empty(), "untranslated strings: {missing:#?}");
}
