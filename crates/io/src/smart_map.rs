//! Smart objects in PSD: the placed-layer blocks (`SoLd`, `PlLd`) and the smart filter stack
//! (`filterFX` inside `SoLd`).
//!
//! Layouts follow the Adobe PSD spec ("Placed Layer", "Placed Layer Data") and Photoshop-authored
//! files (`corpus/photoshop/smart-filters`): a `soLD` descriptor holds the linked-file id (`Idnt`,
//! the uuid of the `lnk2` item), the instance id (`placed`, which keys the `FEid` filter cache),
//! the transform quad (`Trnf`), the source size (`Sz  `), the warp, and when filters are applied a
//! `filterFX` object:
//!
//! ```text
//! filterFX (filterFXStyle): enab, validAtPosition, filterMaskEnable, filterMaskLinked,
//!   filterMaskExtendWithWhite, filterFXList = [ filterFX: Nm, blendOptions {Opct, Md},
//!   enab, hasoptions, FrgC, BckC, Fltr (the filter's own descriptor), filterID ]
//! ```
//!
//! The list is in application order (first = bottom, applied first), like
//! [`SmartObject::smart_filters`](photosplice_doc::SmartObject). Filters PhotoSplice implements map
//! to their command id and dialog parameters; any other filter becomes a
//! [`UNSUPPORTED_FILTER`] entry that keeps its descriptor verbatim (hex in `params.psd`), so it is
//! listed, can be hidden, reordered or deleted, and is written back unchanged.
//!
//! Camera Raw and Displace keep their whole item as a template next to the editable settings
//! (Displace's carries the embedded displacement map, see `displace_map.rs`); so does Perspective
//! Warp (`perspective_warp_map.rs`), whose quads become the planes of its command.

use photosplice_color::{BlendMode, ColorMode, PixelFormat, SampleType};
use photosplice_doc::{LayerMask, SmartFilter, SmartObject};
use photosplice_geom::warp::{BezierMesh, Warp, WarpStyle};
use photosplice_geom::{Affine, Rect as GeomRect};
use photosplice_psd::Compression;
use photosplice_psd::Rect as PsdRect;
use photosplice_psd::descriptor::{Class, Descriptor, Id, ObjectArray, ReferenceItem, UnicodeString, Value, VersionedDescriptor};
use photosplice_psd::filter_effects::{EffectsPlane, FilterEffectsItem};
use photosplice_raster::Surface;
use serde_json::{Map, Value as J, json};

use crate::blocks::{enum_of, get_desc, num};

#[path = "camera_raw_map.rs"]
mod camera_raw;
#[path = "gallery_map.rs"]
mod gallery;
#[path = "displace_map.rs"]
mod displace;
#[path = "perspective_warp_map.rs"]
mod perspective_warp;
#[path = "puppet_map.rs"]
mod puppet;

pub use displace::{embed_map as displace_embed_map, embedded_map as displace_embedded_map, without_map as displace_without_map};

/// Command id of a Photoshop smart filter PhotoSplice does not implement. Its params hold the
/// filter's name, Photoshop filter id and descriptor (`psd`, hex); it renders as a pass-through.
pub const UNSUPPORTED_FILTER: &str = "psd.unsupportedFilter";

/// The smart filter stack of a placed layer, as stored in `filterFX`.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterStack {
    /// `enab`: Layer › Smart Filter › Disable Smart Filters clears it.
    pub enabled: bool,
    pub filters: Vec<SmartFilter>,
    /// `filterMaskEnable`.
    pub mask_enabled: bool,
    /// `filterMaskLinked`.
    pub mask_linked: bool,
}

impl Default for FilterStack {
    fn default() -> Self {
        FilterStack { enabled: true, filters: Vec::new(), mask_enabled: true, mask_linked: false }
    }
}

/// What a `soLD` descriptor says about a smart object.
#[derive(Clone, Debug)]
pub struct Placed {
    pub descriptor: Descriptor,
    /// `Idnt`: uuid of the embedded or linked file (`lnk2` item).
    pub idnt: String,
    /// `placed`: id of this instance (keys the `FEid` filter cache).
    pub placed: String,
    /// Source pixels → document pixels (from `Trnf` and `Sz  `).
    pub transform: Affine,
    /// `filterFX`, if any filters were ever applied.
    pub stack: Option<FilterStack>,
}

fn text_of(d: &Descriptor, key: &str) -> Option<String> {
    match d.get(key)? {
        Value::Text(t) => Some(t.to_string_lossy()),
        _ => None,
    }
}

fn bool_or(d: &Descriptor, key: &str, default: bool) -> bool {
    match d.get(key) {
        Some(Value::Boolean(b)) => *b,
        _ => default,
    }
}

/// The `soLD` descriptor of `SoLd`/`SoLE` block data.
pub fn sold_descriptor(data: &[u8]) -> Option<Descriptor> {
    if data.get(..4)? != b"soLD" {
        return None;
    }
    crate::blocks::parse_prefix_versioned(data.get(8..)?)
}

/// Parses `SoLd`/`SoLE` block data (best effort: `None` when it is not a `soLD` structure).
pub fn parse_sold(data: &[u8]) -> Option<Placed> {
    let d = sold_descriptor(data)?;
    let (idnt, transform) = crate::blocks::parse_smart(b"SoLd", data);
    let placed = text_of(&d, "placed").unwrap_or_default();
    let mut stack = get_desc(&d, "filterFX").map(filter_stack);
    if let Some(stack) = &mut stack {
        drop_moved_puppet_meshes(stack, &d);
    }
    Some(Placed { descriptor: d, idnt, placed, transform, stack })
}

/// A Puppet Warp's stored mesh sits where the layer was when it was built (document pixels); one
/// built on other corners than the layer's own doesn't fit it, so its pins are solved instead.
fn drop_moved_puppet_meshes(stack: &mut FilterStack, d: &Descriptor) {
    let corners = |k: &str| match d.get(k) {
        Some(Value::List(v)) if v.len() == 8 => v.iter().map(|x| num(Some(x))).collect::<Option<Vec<f64>>>(),
        _ => None,
    };
    let quad = corners("nonAffineTransform").or_else(|| corners("Trnf"));
    for f in stack.filters.iter_mut().filter(|f| f.command == puppet::COMMAND) {
        let fits = match (&quad, puppet::built_on(&f.params)) {
            (Some(q), Some(b)) => q.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01),
            _ => false,
        };
        if !fits && let Some(p) = f.params.as_object_mut() {
            p.remove("mesh");
        }
    }
}

/// Records on each imported Puppet Warp mesh the placement it was solved for (`mesh.placement`,
/// [`SmartObject::placement_json`]): once the smart object is moved, transformed or warped, the
/// mesh no longer fits it and the pins are solved instead.
pub(crate) fn pin_puppet_meshes(sm: &mut SmartObject) {
    let placement = sm.placement_json();
    pin_puppet_filters(&mut sm.smart_filters, &placement);
}

/// [`pin_puppet_meshes`] on a list of filters, for `placement`.
pub(crate) fn pin_puppet_filters(filters: &mut [SmartFilter], placement: &J) {
    for f in filters.iter_mut().filter(|f| f.command == puppet::COMMAND) {
        if let Some(m) = f.params.get_mut("mesh").and_then(J::as_object_mut) {
            m.insert("placement".into(), placement.clone());
        }
    }
}

/// Reads a `filterFX` object.
pub fn filter_stack(fx: &Descriptor) -> FilterStack {
    let filters = match fx.get("filterFXList") {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::Descriptor(d) => Some(filter_from_item(d)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    FilterStack {
        enabled: bool_or(fx, "enab", true),
        filters,
        mask_enabled: bool_or(fx, "filterMaskEnable", true),
        mask_linked: bool_or(fx, "filterMaskLinked", false),
    }
}

// ---------- the filters we model ----------

/// Photoshop filter → PhotoSplice command, keyed by the `Fltr` class (and `filterID`).
struct Known {
    class: &'static str,
    filter_id: i32,
    /// `Nm  ` as Photoshop writes it (the menu item, with its ellipsis and mnemonic).
    name: &'static str,
    command: &'static str,
}

const fn code(c: &[u8; 4]) -> i32 {
    i32::from_be_bytes(*c)
}

const KNOWN: [Known; 60] = [
    Known { class: "GsnB", filter_id: code(b"GsnB"), name: "Gaussian Blur...", command: "filter.blur.gaussianBlur" },
    Known { class: "boxblur", filter_id: 840, name: "Box Blur...", command: "filter.blur.boxBlur" },
    Known { class: "MtnB", filter_id: code(b"MtnB"), name: "Motion Blur...", command: "filter.blur.motionBlur" },
    Known { class: "UnsM", filter_id: code(b"UnsM"), name: "Unsharp Mask...", command: "filter.sharpen.unsharpMask" },
    Known { class: "AdNs", filter_id: code(b"AdNs"), name: "Add Noise...", command: "filter.noise.addNoise" },
    Known { class: "Mdn ", filter_id: code(b"Mdn "), name: "Median...", command: "filter.noise.median" },
    Known { class: "HghP", filter_id: code(b"HghP"), name: "High Pass...", command: "filter.other.highPass" },
    Known { class: "Mxm ", filter_id: code(b"Mxm "), name: "Maximum...", command: "filter.other.maximum" },
    Known { class: "Mnm ", filter_id: code(b"Mnm "), name: "Minimum...", command: "filter.other.minimum" },
    Known { class: "Msc ", filter_id: code(b"Msc "), name: "Mosaic...", command: "filter.pixelate.mosaic" },
    // Mezzotint and Color Halftone (storytold/photocraft@badfd6df), Offset and Custom
    // (storytold/photocraft@d0899081), measured in Reference.
    Known { class: "Mztn", filter_id: code(b"Mztn"), name: "Mezzotint...", command: "filter.pixelate.mezzotint" },
    Known { class: "ClrH", filter_id: code(b"ClrH"), name: "Color Halftone...", command: "filter.pixelate.colorHalftone" },
    Known { class: "Ofst", filter_id: code(b"Ofst"), name: "Offset...", command: "filter.other.offset" },
    Known { class: "Cstm", filter_id: code(b"Cstm"), name: "Custom...", command: "filter.other.custom" },
    Known { class: "Embs", filter_id: code(b"Embs"), name: "Emboss...", command: "filter.stylize.emboss" },
    Known { class: "Lvls", filter_id: code(b"Lvls"), name: "Levels...", command: "image.adjustments.levels" },
    Known { class: "Crvs", filter_id: code(b"Crvs"), name: "Curves...", command: "image.adjustments.curves" },
    // Shadows/Highlights at its defaults stores no `Fltr` (`hasoptions` false).
    Known { class: "adaptCorrect", filter_id: 781, name: "Shado&ws/Highlights...", command: "image.adjustments.shadowsHighlights" },
    Known { class: "HStr", filter_id: code(b"HStr"), name: "Hue/Saturation...", command: "image.adjustments.hueSaturation" },
    Known { class: "oilPaint", filter_id: 1065, name: "Oil Paint...", command: "filter.stylize.oilPaint" },
    // Filters without settings (no `Fltr`, `hasoptions` false).
    Known { class: "Invr", filter_id: code(b"Invr"), name: "Invert", command: "image.adjustments.invert" },
    Known { class: "Shrp", filter_id: code(b"Shrp"), name: "Sharpen", command: "filter.sharpen.sharpen" },
    Known { class: "ShrM", filter_id: code(b"ShrM"), name: "Sharpen More", command: "filter.sharpen.sharpenMore" },
    Known { class: "ShrE", filter_id: code(b"ShrE"), name: "Sharpen Edges", command: "filter.sharpen.sharpenEdges" },
    Known { class: "Blr ", filter_id: code(b"Blr "), name: "Blur", command: "filter.blur.blur" },
    Known { class: "BlrM", filter_id: code(b"BlrM"), name: "Blur More", command: "filter.blur.blurMore" },
    Known { class: "Dspc", filter_id: code(b"Dspc"), name: "Despeckle", command: "filter.noise.despeckle" },
    Known { class: "FndE", filter_id: code(b"FndE"), name: "Find Edges", command: "filter.stylize.findEdges" },
    // Measured in Reference (storytold/photocraft@7d36b417).
    Known { class: "Fct ", filter_id: code(b"Fct "), name: "Facet", command: "filter.pixelate.facet" },
    Known { class: "Frgm", filter_id: code(b"Frgm"), name: "Fragment", command: "filter.pixelate.fragment" },
    Known { class: "Slrz", filter_id: code(b"Slrz"), name: "Solarize", command: "filter.stylize.solarize" },
    // Distort, with the keys, enum codes and key order Reference 27 writes (one smart object per
    // filter saved from Reference and read back; ported from storytold/photocraft@b464a334).
    // Shear isn't mapped yet: its curve lives on Reference's own grid.
    Known { class: "Pnch", filter_id: code(b"Pnch"), name: "Pinch...", command: "filter.distort.pinch" },
    Known { class: "Plr ", filter_id: code(b"Plr "), name: "Polar Coordinates...", command: "filter.distort.polarCoordinates" },
    Known { class: "Rple", filter_id: code(b"Rple"), name: "Ripple...", command: "filter.distort.ripple" },
    Known { class: "Sphr", filter_id: code(b"Sphr"), name: "Spherize...", command: "filter.distort.spherize" },
    Known { class: "Twrl", filter_id: code(b"Twrl"), name: "Twirl...", command: "filter.distort.twirl" },
    Known { class: "Wave", filter_id: code(b"Wave"), name: "Wave...", command: "filter.distort.wave" },
    Known { class: "ZgZg", filter_id: code(b"ZgZg"), name: "ZigZag...", command: "filter.distort.zigZag" },
    // Smart Sharpen has a numeric filterID and a stringID class, like Box Blur (storytold/photocraft@96bff5d7).
    Known { class: SMART_SHARPEN, filter_id: 1131, name: "Smart Sharpen...", command: "filter.sharpen.smartSharpen" },
    Known { class: "DstS", filter_id: code(b"DstS"), name: "Dust & Scratches...", command: "filter.noise.dustAndScratches" },
    // Stylize and Pixelate (storytold/photocraft@a99ad585, @b43be752).
    Known { class: "Dfs ", filter_id: code(b"Dfs "), name: "Diffuse...", command: "filter.stylize.diffuse" },
    Known { class: "TrcC", filter_id: code(b"TrcC"), name: "Trace Contour...", command: "filter.stylize.traceContour" },
    Known { class: "Crst", filter_id: code(b"Crst"), name: "Crystallize...", command: "filter.pixelate.crystallize" },
    Known { class: "Pntl", filter_id: code(b"Pntl"), name: "Pointillize...", command: "filter.pixelate.pointillize" },
    Known { class: "Wnd ", filter_id: code(b"Wnd "), name: "Wind...", command: "filter.stylize.wind" },
    Known { class: "Extr", filter_id: code(b"Extr"), name: "Extrude...", command: "filter.stylize.extrude" },
    Known { class: "Tls ", filter_id: code(b"Tls "), name: "Tiles...", command: "filter.stylize.tiles" },
    // Surface Blur, Smart Blur and Radial Blur (storytold/photocraft@ef4e9214). Radial Blur at its
    // defaults stores no `Fltr` (`hasoptions` false); that entry is kept verbatim.
    Known { class: "surfaceBlur", filter_id: 1135, name: "Surface Blur...", command: "filter.blur.surfaceBlur" },
    Known { class: "SmrB", filter_id: code(b"SmrB"), name: "Smart Blur...", command: "filter.blur.smartBlur" },
    Known { class: "RdlB", filter_id: code(b"RdlB"), name: "Radial Blur...", command: "filter.blur.radialBlur" },
    // Measured in Reference 28 (kit 95).
    Known { class: "Dntr", filter_id: code(b"Dntr"), name: "De-Interlace...", command: "filter.video.deInterlace" },
    Known { class: "NTSC", filter_id: code(b"NTSC"), name: "NTSC Colors", command: "filter.video.ntscColors" },
    Known { class: "LnsF", filter_id: code(b"LnsF"), name: "Lens Flare...", command: "filter.render.lensFlare" },
    Known { class: "denoise", filter_id: 784, name: "Reduce Noise...", command: "filter.noise.reduceNoise" },
    Known { class: "shapeBlur", filter_id: 880, name: "Shape Blur...", command: "filter.blur.shapeBlur" },
    Known { class: "Avrg", filter_id: code(b"Avrg"), name: "Average", command: "filter.blur.average" },
    Known { class: "Clds", filter_id: code(b"Clds"), name: "Clouds", command: "filter.render.clouds" },
    Known { class: "DfrC", filter_id: code(b"DfrC"), name: "Difference Clouds", command: "filter.render.differenceClouds" },
    Known { class: "Fbrs", filter_id: code(b"Fbrs"), name: "Fibers...", command: "filter.render.fibers" },
    Known { class: "HsbP", filter_id: code(b"HsbP"), name: "HSB/HSL", command: "filter.other.hsbHsl" },
];

// ---------- settings tables and readers of the mapped filters ----------
//
// Each filter was measured in Reference: applied to a smart object, the PSD saved and `filterFX`
// read back. Missing keys, wrong value types, out-of-range numbers and unknown enum values keep
// the entry verbatim (an [`UNSUPPORTED_FILTER`]); params with no PSD equivalent are reported on
// save, never guessed. Reference stores no random seed for any of these: our `seed` is not
// written.

/// Reference enum value ↔ our parameter value, per filter setting.
type EnumTable = [(&'static str, &'static str)];
const RIPPLE_SIZE: [(&str, &str); 3] = [("Sml ", "small"), ("Mdm ", "medium"), ("Lrg ", "large")];
const SPHERIZE_MODE: [(&str, &str); 3] = [("Nrml", "normal"), ("HrzO", "horizontalOnly"), ("VrtO", "verticalOnly")];
const POLAR_MODE: [(&str, &str); 2] = [("RctP", "rectangularToPolar"), ("PlrR", "polarToRectangular")];
const ZIGZAG_STYLE: [(&str, &str); 3] = [("PndR", "pondRipples"), ("OtFr", "outFromCenter"), ("ArnC", "aroundCenter")];
const WAVE_TYPE: [(&str, &str); 3] = [("WvSn", "sine"), ("WvTr", "triangle"), ("WvSq", "square")];
const UNDEFINED_AREAS: [(&str, &str); 2] = [("WrpA", "wrap"), ("RptE", "repeat")];
/// HSB/HSL's `Inpt` (Input Mode) and `Otpt` (Row Order), both `ClrS` (kit 102).
const HSB_MODELS: [(&str, &str); 3] = [("RGBC", "rgb"), ("HSBl", "hsb"), ("HSLC", "hsl")];
/// Diffuse's `Md  ` (`DfsM`); `anisotropic` is a long id.
const DIFFUSE_MODES: [(&str, &str); 4] = [("Nrml", "normal"), ("DrkO", "darkenOnly"), ("LghO", "lightenOnly"), ("anisotropic", "anisotropic")];
/// Trace Contour's `Edg ` (`CntE`).
const TRACE_EDGES: [(&str, &str); 2] = [("Upr ", "upper"), ("Lwr ", "lower")];
/// Wind's `WndM` and `Drct`: Reference's `Left` streaks extend to the left of an edge, which is
/// our wind from the right.
const WIND_METHODS: [(&str, &str); 3] = [("Wnd ", "wind"), ("Blst", "blast"), ("Stgr", "stagger")];
const WIND_DIRECTIONS: [(&str, &str); 2] = [("Left", "fromRight"), ("Rght", "fromLeft")];
/// Extrude's `ExtT` and `ExtR`, Tiles' `FlCl`.
const EXTRUDE_TYPES: [(&str, &str); 2] = [("Blks", "blocks"), ("Pyrm", "pyramids")];
const EXTRUDE_DEPTHS: [(&str, &str); 2] = [("Rndm", "random"), ("LvlB", "levelBased")];
const TILE_FILLS: [(&str, &str); 4] = [("FlBc", "background"), ("FlFr", "foreground"), ("FlIn", "inverse"), ("FlSm", "unaltered")];
/// Smart Blur's `SmBQ` / `SmBM`, Radial Blur's `BlrM` / `BlrQ`.
const SMART_BLUR_QUALITY: [(&str, &str); 3] = [("SBQL", "low"), ("SBQM", "medium"), ("SBQH", "high")];
const SMART_BLUR_MODE: [(&str, &str); 3] = [("SBMN", "normal"), ("SBME", "edgeOnly"), ("SBMO", "overlayEdge")];
const RADIAL_METHOD: [(&str, &str); 2] = [("Spn ", "spin"), ("Zm  ", "zoom")];
const RADIAL_QUALITY: [(&str, &str); 3] = [("Drft", "draft"), ("Gd  ", "good"), ("Bst ", "best")];
/// De-Interlace's `IntE` (fields eliminated) and `IntC` (how they are filled again).
const DEINTERLACE_FIELDS: [(&str, &str); 2] = [("ElmO", "oddFields"), ("ElmE", "evenFields")];
const DEINTERLACE_FILL: [(&str, &str); 2] = [("CrtI", "interpolation"), ("CrtD", "duplication")];
/// Lens Flare's `Lns ` enum: 50-300mm Zoom, 35mm Prime, 105mm Prime, Movie Prime.
const LENS_TYPES: [(&str, &str); 4] = [("Zm  ", "zoom"), ("Nkn ", "prime35"), ("Nkn1", "prime105"), ("PnVs", "moviePrime")];
/// Lens Flare's centre, a fraction of the image (the engine's range).
const FLARE_CENTRE: (f64, f64) = (-0.5, 1.5);

/// Mezzotint's `MztT` enum codes and our `type` values (measured in Reference by rendering each).
const MEZZOTINT_TYPES: [(&str, &str); 10] = [
    ("FnDt", "fineDots"),
    ("MdmD", "mediumDots"),
    ("GrnD", "grainyDots"),
    ("CrsD", "coarseDots"),
    ("ShrL", "shortLines"),
    ("MdmL", "mediumLines"),
    ("LngL", "longLines"),
    ("ShSt", "shortStrokes"),
    ("MdmS", "mediumStrokes"),
    ("LngS", "longStrokes"),
];
/// Offset › Undefined Areas: the `FlMd` enum (`Fl  `) and our `undefinedAreas`. On a layer
/// Reference labels `Bckg` "Set to Transparent"; a smart object is always a layer.
const OFFSET_FILL: [(&str, &str); 3] = [("Wrp ", "wrap"), ("Rpt ", "repeat"), ("Bckg", "transparent")];

/// `long` ranges, the engine's (and Reference's dialogs').
const CELL_SIZE: (i32, i32) = (3, 300);
const EXTRUDE_SIZE: (i32, i32) = (2, 255);
const EXTRUDE_DEPTH: (i32, i32) = (1, 255);
const TILE_COUNT: (i32, i32) = (1, 99);
const TILE_OFFSET: (i32, i32) = (1, 99);
/// Color Halftone's max radius and screen angles.
const HALFTONE_RADIUS: (i32, i32) = (4, 127);
const HALFTONE_ANGLE: (i32, i32) = (-360, 360);
/// Custom's matrix cells, Scale and Offset.
const CUSTOM_CELL: (i32, i32) = (-999, 999);
const CUSTOM_SCALE: (i32, i32) = (1, 9999);
const CUSTOM_OFFSET: (i32, i32) = (-9999, 9999);

const SMART_SHARPEN: &str = "smartSharpen";
/// Smart Sharpen's keys: `presetKind` (`presetKindType` enum, only on the default entry),
/// `useLegacy`, `Amnt` (#Prc), `Rds ` (#Pxl), `noiseReduction` (#Prc), `blur` (`blurType` enum:
/// `GsnB`, `lensBlur` or `MtnB`; Motion Blur adds `Angl`).
const SMART_SHARPEN_KEYS: [&str; 6] = ["presetKind", "useLegacy", "Amnt", "Rds ", "noiseReduction", "blur"];

/// Our value for the enum `key` in `d` through `table`; with `type_id`, the enum must be of that
/// type. `None`: absent, another type or a value we don't know.
fn enum_in(d: &Descriptor, key: &str, type_id: Option<&str>, table: &EnumTable) -> Option<&'static str> {
    let Some(Value::Enumerated { type_id: t, value }) = d.get(key) else { return None };
    if type_id.is_some_and(|id| t.as_bytes() != id.as_bytes()) {
        return None;
    }
    table.iter().find(|(psd, _)| value.as_bytes() == psd.as_bytes()).map(|(_, ours)| *ours)
}

/// The enum Reference stores (type `type_id`) for our `p[key]` (`default` when absent); `Err`
/// for a value that isn't one of `table`'s.
fn enum_out(p: &J, key: &str, default: &str, type_id: &str, table: &EnumTable) -> Result<Value, String> {
    let ours = match p.get(key) {
        None => default,
        Some(v) => v.as_str().ok_or_else(|| format!("`{key}` is not text"))?,
    };
    let (psd, _) = table.iter().find(|(_, o)| *o == ours).ok_or_else(|| format!("{key} `{ours}` has no PSD equivalent"))?;
    Ok(enumv(type_id, psd))
}

/// The `long` at `key` when it lies in `lo..=hi`.
fn int_in(d: &Descriptor, key: &str, lo: i32, hi: i32) -> Option<i32> {
    int(d, key).filter(|v| (lo..=hi).contains(v))
}

/// A `UntF` value in `unit`, finite and within `lo..=hi`.
fn unit_in(d: &Descriptor, key: &str, u: &[u8; 4], lo: f64, hi: f64) -> Option<f64> {
    match d.get(key)? {
        Value::UnitFloat { unit, value } if unit == u && value.is_finite() && (lo..=hi).contains(value) => Some(*value),
        _ => None,
    }
}

/// `v` when it lies in `lo..=hi`: out-of-range settings are not opened as editable filters, so a
/// re-save keeps Reference's value instead of a clamped one.
fn in_range(v: f64, lo: f64, hi: f64) -> Option<f64> {
    (lo..=hi).contains(&v).then_some(v)
}

/// The `bool` at `key`.
fn bool_at(d: &Descriptor, key: &str) -> Option<bool> {
    match d.get(key)? {
        Value::Boolean(b) => Some(*b),
        _ => None,
    }
}

/// True when `d` holds only `keys`: a filter with a setting we don't model (Radial Blur's
/// off-centre centre, for one) is kept verbatim rather than losing it.
fn only_keys(d: &Descriptor, keys: &[&str]) -> bool {
    d.items.iter().all(|(k, _)| keys.iter().any(|x| k.is(x)))
}

/// An `RGBC` object (0–255) as our `[r, g, b, 1]` colour param (0–1).
fn rgbc_colour(d: &Descriptor) -> Option<J> {
    let c = |k: &str| px(d, k).map(|v| (v / 255.0).clamp(0.0, 1.0));
    Some(json!([c("Rd  ")?, c("Grn ")?, c("Bl  ")?, 1.0]))
}

/// A `[r, g, b(, a)]` (0–1) or `#rrggbb` colour param as an `RGBC` descriptor (0–255), the
/// `default` grey level when absent.
fn colour_rgbc(v: Option<&J>, default: f64) -> Result<Value, String> {
    let Some(v) = v else { return Ok(rgbc(default)) };
    let rgb = match v {
        J::Array(a) => (|| Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?, a.get(2)?.as_f64()?]))(),
        J::String(h) if h.len() == 7 && h.starts_with('#') => {
            let ch = |j: usize| h.get(j..j + 2).and_then(|s| u8::from_str_radix(s, 16).ok()).map(|v| f64::from(v) / 255.0);
            (|| Some([ch(1)?, ch(3)?, ch(5)?]))()
        }
        _ => None,
    };
    let rgb = rgb.filter(|c| c.iter().all(|v| v.is_finite())).ok_or("a colour is not [r, g, b] or #rrggbb")?;
    let c = |v: f64| Value::Double(v.clamp(0.0, 1.0) * 255.0);
    Ok(Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", c(rgb[0])).with("Grn ", c(rgb[1])).with("Bl  ", c(rgb[2]))))
}

/// `filter.noise.reduceNoise` params: `ClNs` and `Shrp` (#Prc), `removeJPEGArtifact` and a
/// `channelDenoise` list whose composite entry holds `Amnt` (strength) and `EdgF` (preserve
/// details). Advanced mode's per-channel entries are not modelled: such a filter stays verbatim.
fn reduce_noise_params(f: &Descriptor) -> Option<J> {
    if !only_keys(f, &["ClNs", "Shrp", "removeJPEGArtifact", "channelDenoise"]) {
        return None;
    }
    let Some(Value::List(list)) = f.get("channelDenoise") else { return None };
    let [Value::Descriptor(c)] = list.as_slice() else { return None };
    if !only_keys(c, &["Chnl", "Amnt", "EdgF"]) || channel_key(c) != Some("") {
        return None;
    }
    Some(json!({
        "strength": int_in(c, "Amnt", 0, 10)?,
        "preserveDetails": int_in(c, "EdgF", 0, 100)?,
        "reduceColorNoise": unit_in(f, "ClNs", b"#Prc", 0.0, 100.0)?,
        "sharpenDetails": unit_in(f, "Shrp", b"#Prc", 0.0, 100.0)?,
        "removeJpegArtifact": bool_at(f, "removeJPEGArtifact")?,
    }))
}

/// `filter.render.lensFlare` params: `Brgh` (%), the `FlrC` point as fractions of the image and
/// the `Lns ` type.
fn lens_flare_params(f: &Descriptor) -> Option<J> {
    if !only_keys(f, &["Brgh", "FlrC", "Lns "]) {
        return None;
    }
    let c = get_desc(f, "FlrC")?;
    let at = |k: &str| px(c, k).and_then(|v| in_range(v, FLARE_CENTRE.0, FLARE_CENTRE.1));
    Some(json!({
        "brightness": int_in(f, "Brgh", 10, 300)?,
        "centerX": at("Hrzn")?,
        "centerY": at("Vrtc")?,
        "lens": enum_in(f, "Lns ", Some("Lns "), &LENS_TYPES)?,
    }))
}

/// `filter.sharpen.smartSharpen` params. Our Smart Sharpen removes a Gaussian blur, non-legacy:
/// Lens Blur (Reference's default), Motion Blur, legacy mode or any other key keep the entry
/// verbatim. `presetKind` only names the dialog's preset: accepted on open, not kept or written
/// (Reference leaves it out of entries with explicit values).
fn smart_sharpen_params(f: &Descriptor) -> Option<J> {
    if !only_keys(f, &SMART_SHARPEN_KEYS) {
        return None;
    }
    let Some(Value::Boolean(false)) = f.get("useLegacy") else { return None };
    let Some(Value::Enumerated { type_id, value }) = f.get("blur") else { return None };
    if !type_id.is("blurType") || !value.is("GsnB") {
        return None;
    }
    match f.get("presetKind") {
        None => {}
        Some(Value::Enumerated { type_id, .. }) if type_id.is("presetKindType") => {}
        Some(_) => return None,
    }
    Some(json!({
        "amount": unit_in(f, "Amnt", b"#Prc", 1.0, 500.0)?,
        "radius": unit_in(f, "Rds ", b"#Pxl", 0.1, 64.0)?,
        "reduceNoise": unit_in(f, "noiseReduction", b"#Prc", 0.0, 100.0)?,
    }))
}

/// Tiles' params; its fills use the colours the entry carries (`FrgC`, `BckC`). `None` when a
/// setting, or a colour that is there, can't be read.
fn tiles_params(f: &Descriptor, item: &Descriptor) -> Option<J> {
    let mut out = Map::new();
    out.insert("count".into(), json!(int_in(f, "TlNm", TILE_COUNT.0, TILE_COUNT.1)?));
    out.insert("maxOffset".into(), json!(int_in(f, "TlOf", TILE_OFFSET.0, TILE_OFFSET.1)?));
    out.insert("fill".into(), json!(enum_in(f, "FlCl", Some("FlCl"), &TILE_FILLS)?));
    for (psd, ours) in [("FrgC", "foreground"), ("BckC", "background")] {
        if item.get(psd).is_some() {
            out.insert(ours.into(), get_desc(item, psd).and_then(rgbc_colour)?);
        }
    }
    Some(J::Object(out))
}

/// Color Halftone's `Rds ` (max radius) and `Ang1`..`Ang4` (screen angles) longs, read within
/// the dialog's ranges; anything else is kept verbatim.
fn color_halftone_params(f: &Descriptor) -> Option<J> {
    let angle = |k: &str| int_in(f, k, HALFTONE_ANGLE.0, HALFTONE_ANGLE.1);
    Some(json!({
        "maxRadius": int_in(f, "Rds ", HALFTONE_RADIUS.0, HALFTONE_RADIUS.1)?,
        "channel1": angle("Ang1")?,
        "channel2": angle("Ang2")?,
        "channel3": angle("Ang3")?,
        "channel4": angle("Ang4")?,
    }))
}

/// `filter.other.custom` params for a `Cstm` filter: `Mtrx` is 25 longs, row-major 5 × 5. Values
/// outside Reference's ranges are not modelled (the filter stays verbatim).
fn custom_params(f: &Descriptor) -> Option<J> {
    let Some(Value::List(m)) = f.get("Mtrx") else { return None };
    if m.len() != 25 {
        return None;
    }
    let kernel: Option<Vec<J>> = m.iter().map(|v| int_value(v).filter(|v| (CUSTOM_CELL.0..=CUSTOM_CELL.1).contains(v)).map(|v| json!(v))).collect();
    let scale = int_in(f, "Scl ", CUSTOM_SCALE.0, CUSTOM_SCALE.1)?;
    let offset = int_in(f, "Ofst", CUSTOM_OFFSET.0, CUSTOM_OFFSET.1)?;
    Some(json!({"kernel": kernel?, "scale": scale, "offset": offset}))
}

/// A whole-number setting as a long, clamped to `range` like the engine clamps it; a fraction
/// has no PSD equivalent (Reference stores these as integers).
fn whole(v: f64, (lo, hi): (i32, i32), what: &str) -> Result<Value, String> {
    if v.fract() != 0.0 {
        return Err(format!("{what} ({v}) is not a whole number"));
    }
    Ok(Value::Integer(v.clamp(f64::from(lo), f64::from(hi)) as i32))
}

/// [`KNOWN`] filters that have no settings.
const PLAIN: [&str; 13] = ["Invr", "Shrp", "ShrM", "ShrE", "Blr ", "BlrM", "Dspc", "FndE", "Fct ", "Frgm", "Slrz", "NTSC", "Avrg"];
/// Fibers' `Vrnc` and `Strg` longs, the dialog's (and the engine's) ranges.
const FIBERS_RANGE: (i32, i32) = (1, 64);

/// The entry's colours (`FrgC`, `BckC`) as `foreground` / `background` params, for the filters
/// that draw with them (Clouds, Difference Clouds, Fibers). `None` when one that is there can't
/// be read.
fn entry_colours(item: &Descriptor, mut out: J) -> Option<J> {
    for (psd, ours) in [("FrgC", "foreground"), ("BckC", "background")] {
        if item.get(psd).is_some() {
            out.as_object_mut()?.insert(ours.into(), get_desc(item, psd).and_then(rgbc_colour)?);
        }
    }
    Some(out)
}

/// Hue/Saturation's colour ranges in `LclR` order (1 = reds … 6 = magentas), as the
/// `image.adjustments.hueSaturation` parameters name them.
const HUE_RANGES: [&str; 6] = ["reds", "yellows", "greens", "cyans", "blues", "magentas"];

/// `HStr` settings: `Clrz` and an `Adjs` list whose entry without `LclR` is the master (hue,
/// saturation, lightness) and whose `LclR` 1–6 entries are colour ranges with their four bounds.
fn hue_saturation_params(f: &Descriptor) -> Option<J> {
    let mut out = Map::new();
    out.insert("colorize".into(), J::Bool(bool_or(f, "Clrz", false)));
    for a in adjustment_list(f)? {
        let hsl = json!({"hue": int(a, "H   ")?, "saturation": int(a, "Strt")?, "lightness": int(a, "Lght")?});
        match int(a, "LclR") {
            None => {
                if let J::Object(m) = hsl {
                    out.extend(m);
                }
            }
            Some(r) => {
                let key = HUE_RANGES.get(usize::try_from(r).ok()?.checked_sub(1)?)?;
                let mut o = hsl;
                o["range"] = json!([int(a, "BgnR")?, int(a, "BgnS")?, int(a, "EndS")?, int(a, "EndR")?]);
                out.insert((*key).into(), o);
            }
        }
    }
    Some(J::Object(out))
}

/// The `HStr` descriptor for [`hue_saturation_params`]' parameters.
fn hue_saturation_fltr(d: Descriptor, p: &J) -> Result<Descriptor, String> {
    let obj = p.as_object().ok_or("parameters are not an object")?;
    let allowed = ["colorize", "hue", "saturation", "lightness"];
    if let Some(k) = obj.keys().find(|k| !is_meta(k) && !allowed.contains(&k.as_str()) && !HUE_RANGES.contains(&k.as_str())) {
        return Err(format!("setting `{k}` has no PSD equivalent"));
    }
    let hsl = |a: Descriptor, o: &J| a.with("H   ", pi(o, "hue", 0.0)).with("Strt", pi(o, "saturation", 0.0)).with("Lght", pi(o, "lightness", 0.0));
    let mut list = vec![Value::Descriptor(hsl(Descriptor::new("Hst2"), p))];
    for (i, key) in HUE_RANGES.iter().enumerate() {
        let Some(o) = p.get(*key) else { continue };
        let b: Vec<f64> = o.get("range").and_then(J::as_array).map(|v| v.iter().filter_map(J::as_f64).collect()).unwrap_or_default();
        let [b0, b1, b2, b3] = b.as_slice() else { return Err(format!("`{key}` has no four range bounds")) };
        let bound = |v: f64| Value::Integer(v.round().clamp(-720.0, 720.0) as i32);
        let a = Descriptor::new("Hst2").with("LclR", Value::Integer(i as i32 + 1)).with("BgnR", bound(*b0)).with("BgnS", bound(*b1)).with("EndS", bound(*b2)).with("EndR", bound(*b3));
        list.push(Value::Descriptor(hsl(a, o)));
    }
    Ok(d.with("presetKind", Value::Enumerated { type_id: Id::new("presetKindType"), value: Id::new("presetKindCustom") })
        .with("Clrz", Value::Boolean(p.get("colorize").and_then(J::as_bool).unwrap_or(false)))
        .with("Adjs", Value::List(list)))
}

fn known_by_command(command: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| k.command == command)
}

/// RGB channel references in Levels/Curves (`Chnl` enum) and their parameter keys ("" = the
/// composite: top-level keys).
const CHANNELS: [(&[u8; 4], &str); 4] = [(b"Cmps", ""), (b"Rd  ", "red"), (b"Grn ", "green"), (b"Bl  ", "blue")];

fn px(d: &Descriptor, key: &str) -> Option<f64> {
    num(d.get(key)).filter(|v| v.is_finite())
}

fn int(d: &Descriptor, key: &str) -> Option<i32> {
    match d.get(key)? {
        Value::Integer(i) => Some(*i),
        _ => None,
    }
}

fn channel_key(d: &Descriptor) -> Option<&'static str> {
    let Some(Value::Reference(items)) = d.get("Chnl") else { return None };
    let Some(ReferenceItem::Enumerated { value, .. }) = items.first() else { return None };
    CHANNELS.iter().find(|(c, _)| value.as_bytes() == &c[..]).map(|(_, k)| *k)
}

fn adjustment_list(d: &Descriptor) -> Option<Vec<&Descriptor>> {
    let Some(Value::List(items)) = d.get("Adjs") else { return None };
    items
        .iter()
        .map(|v| match v {
            Value::Descriptor(x) => Some(x),
            _ => None,
        })
        .collect()
}

fn levels_params(f: &Descriptor) -> Option<J> {
    let mut out = Map::new();
    for a in adjustment_list(f)? {
        let key = channel_key(a)?;
        let mut o = Map::new();
        let pair = |k: &str| match a.get(k) {
            Some(Value::List(v)) if v.len() == 2 => Some((int_value(&v[0])?, int_value(&v[1])?)),
            _ => None,
        };
        if let Some((lo, hi)) = pair("Inpt") {
            o.insert("inBlack".into(), json!(lo));
            o.insert("inWhite".into(), json!(hi));
        }
        if let Some(g) = px(a, "Gmm ") {
            o.insert("gamma".into(), json!(g));
        }
        if let Some((lo, hi)) = pair("Otpt") {
            o.insert("outBlack".into(), json!(lo));
            o.insert("outWhite".into(), json!(hi));
        }
        if key.is_empty() {
            out.extend(o);
        } else {
            out.insert(key.into(), J::Object(o));
        }
    }
    Some(J::Object(out))
}

fn int_value(v: &Value) -> Option<i32> {
    match v {
        Value::Integer(i) => Some(*i),
        _ => None,
    }
}

fn curves_params(f: &Descriptor) -> Option<J> {
    let mut out = Map::new();
    for a in adjustment_list(f)? {
        let key = channel_key(a)?;
        // A pencil-drawn curve is a mapping of 256 output levels (`Mpng`) instead of points.
        if let Some(Value::List(map)) = a.get("Mpng") {
            let map: Option<Vec<J>> = map.iter().map(|v| int_value(v).map(|o| json!(o.clamp(0, 255)))).collect();
            out.insert(if key.is_empty() { "points".into() } else { key.into() }, J::Array(map.filter(|m| m.len() == 256)?));
            out.insert("pencil".into(), J::Bool(true));
            continue;
        }
        let Some(Value::List(pts)) = a.get("Crv ") else { return None };
        let pts: Option<Vec<J>> = pts
            .iter()
            .map(|p| match p {
                Value::Descriptor(p) => Some(json!([px(p, "Hrzn")?, px(p, "Vrtc")?])),
                _ => None,
            })
            .collect();
        out.insert(if key.is_empty() { "points".into() } else { key.into() }, J::Array(pts?));
    }
    Some(J::Object(out))
}

/// Our command and parameters for a known Reference filter; `None` when the filter (or one of
/// its settings) is not modelled. `item` is the whole `filterFX` entry (Pointillize and Tiles
/// read its colours).
fn known_params(class: &str, f: Option<&Descriptor>, item: &Descriptor) -> Option<(&'static str, J)> {
    let k = KNOWN.iter().find(|k| k.class == class)?;
    let params = match (class, f) {
        ("adaptCorrect", None) => json!({}),
        (c, _) if PLAIN.contains(&c) => json!({}),
        // Clouds store no settings, not even a seed (kits 95, 100): only the colours they draw in.
        ("Clds" | "DfrC", None) => entry_colours(item, json!({}))?,
        (_, None) => return None,
        ("Fbrs", Some(f)) => entry_colours(
            item,
            json!({
                "variance": int_in(f, "Vrnc", FIBERS_RANGE.0, FIBERS_RANGE.1)?,
                "strength": int_in(f, "Strg", FIBERS_RANGE.0, FIBERS_RANGE.1)?,
                "seed": int(f, "RndS")?.cast_unsigned(),
            }),
        )?,
        ("GsnB" | "boxblur" | "Mdn " | "HghP" | "Mxm " | "Mnm ", Some(f)) => json!({"radius": px(f, "Rds ")?}),
        ("MtnB", Some(f)) => json!({"angle": int(f, "Angl")?, "distance": px(f, "Dstn")?}),
        ("UnsM", Some(f)) => json!({"amount": px(f, "Amnt")?, "radius": px(f, "Rds ")?, "threshold": int(f, "Thsh")?}),
        ("AdNs", Some(f)) => {
            let dist = match enum_of(f, "Dstr")? {
                b"Unfr" => "uniform",
                b"Gsn " => "gaussian",
                _ => return None,
            };
            let mono = match f.get("Mnch") {
                Some(Value::Boolean(b)) => *b,
                _ => return None,
            };
            json!({"amount": px(f, "Nose")?, "distribution": dist, "monochromatic": mono, "seed": int(f, "FlRs").unwrap_or(0)})
        }
        ("Msc ", Some(f)) => json!({"cellSize": px(f, "ClSz")?}),
        ("Embs", Some(f)) => json!({"angle": int(f, "Angl")?, "height": int(f, "Hght")?, "amount": int(f, "Amnt")?}),
        ("Mztn", Some(f)) => json!({"type": enum_in(f, "MztT", None, &MEZZOTINT_TYPES)?}),
        ("ClrH", Some(f)) => color_halftone_params(f)?,
        ("Ofst", Some(f)) => json!({"horizontal": int(f, "Hrzn")?, "vertical": int(f, "Vrtc")?, "undefinedAreas": enum_in(f, "Fl  ", None, &OFFSET_FILL)?}),
        ("Cstm", Some(f)) => custom_params(f)?,
        ("Pnch", Some(f)) => json!({"amount": int(f, "Amnt")?}),
        ("Twrl", Some(f)) => json!({"angle": int(f, "Angl")?}),
        ("Rple", Some(f)) => json!({"amount": int(f, "Amnt")?, "size": enum_in(f, "RplS", None, &RIPPLE_SIZE)?}),
        ("Sphr", Some(f)) => json!({"amount": int(f, "Amnt")?, "mode": enum_in(f, "SphM", None, &SPHERIZE_MODE)?}),
        ("Plr ", Some(f)) => json!({"mode": enum_in(f, "Cnvr", None, &POLAR_MODE)?}),
        ("HsbP", Some(f)) => json!({"inputMode": enum_in(f, "Inpt", Some("ClrS"), &HSB_MODELS)?, "rowOrder": enum_in(f, "Otpt", Some("ClrS"), &HSB_MODELS)?}),
        ("ZgZg", Some(f)) => json!({"amount": int(f, "Amnt")?, "ridges": int(f, "NmbR")?, "style": enum_in(f, "ZZTy", None, &ZIGZAG_STYLE)?}),
        ("Wave", Some(f)) => {
            // Our Wave has no Scale: a scaled wave stays verbatim rather than lose it.
            if int(f, "SclH")? != 100 || int(f, "SclV")? != 100 {
                return None;
            }
            json!({
                "type": enum_in(f, "Wvtp", None, &WAVE_TYPE)?,
                "generators": int(f, "NmbG")?,
                "wavelengthMin": int(f, "WLMn")?,
                "wavelengthMax": int(f, "WLMx")?,
                "amplitudeMin": int(f, "AmMn")?,
                "amplitudeMax": int(f, "AmMx")?,
                "undefinedAreas": enum_in(f, "UndA", None, &UNDEFINED_AREAS)?,
                // `RndS` is a signed long; the seed is its bit pattern.
                "seed": int(f, "RndS")?.cast_unsigned(),
            })
        }
        (SMART_SHARPEN, Some(f)) => smart_sharpen_params(f)?,
        ("DstS", Some(f)) if only_keys(f, &["Rds ", "Thsh"]) => json!({"radius": int_in(f, "Rds ", 1, 500)?, "threshold": int_in(f, "Thsh", 0, 255)?}),
        ("Dfs ", Some(f)) => json!({"mode": enum_in(f, "Md  ", Some("DfsM"), &DIFFUSE_MODES)?}),
        ("TrcC", Some(f)) => json!({"level": int_in(f, "Lvl ", 0, 255)?, "edge": enum_in(f, "Edg ", Some("CntE"), &TRACE_EDGES)?}),
        ("Crst", Some(f)) => json!({"cellSize": int_in(f, "ClSz", CELL_SIZE.0, CELL_SIZE.1)?}),
        ("Pntl", Some(f)) => {
            let mut p = json!({"cellSize": int_in(f, "ClSz", CELL_SIZE.0, CELL_SIZE.1)?});
            // Pointillize paints the gaps in the background colour the entry carries.
            if item.get("BckC").is_some() {
                p["background"] = get_desc(item, "BckC").and_then(rgbc_colour)?;
            }
            p
        }
        ("Wnd ", Some(f)) => json!({
            "method": enum_in(f, "WndM", Some("WndM"), &WIND_METHODS)?,
            "direction": enum_in(f, "Drct", Some("Drct"), &WIND_DIRECTIONS)?,
        }),
        ("Extr", Some(f)) => json!({
            "type": enum_in(f, "ExtT", Some("ExtT"), &EXTRUDE_TYPES)?,
            "size": int_in(f, "ExtS", EXTRUDE_SIZE.0, EXTRUDE_SIZE.1)?,
            "depth": int_in(f, "ExtD", EXTRUDE_DEPTH.0, EXTRUDE_DEPTH.1)?,
            "depthMode": enum_in(f, "ExtR", Some("ExtR"), &EXTRUDE_DEPTHS)?,
            "solidFrontFaces": bool_at(f, "ExtF")?,
            "maskIncompleteBlocks": bool_at(f, "ExtM")?,
        }),
        ("Tls ", Some(f)) => tiles_params(f, item)?,
        ("surfaceBlur", Some(f)) if only_keys(f, &["Rds ", "Thsh"]) => json!({
            "radius": in_range(px(f, "Rds ")?, 1.0, 100.0)?,
            "threshold": int_in(f, "Thsh", 2, 255)?,
        }),
        ("SmrB", Some(f)) if only_keys(f, &["Rds ", "Thsh", "SmBQ", "SmBM"]) => json!({
            "radius": in_range(px(f, "Rds ")?, 0.1, 100.0)?,
            "threshold": in_range(px(f, "Thsh")?, 0.1, 100.0)?,
            "quality": enum_in(f, "SmBQ", None, &SMART_BLUR_QUALITY)?,
            "mode": enum_in(f, "SmBM", None, &SMART_BLUR_MODE)?,
        }),
        ("RdlB", Some(f)) if only_keys(f, &["Amnt", "BlrM", "BlrQ"]) => json!({
            "amount": int_in(f, "Amnt", 1, 100)?,
            "method": enum_in(f, "BlrM", None, &RADIAL_METHOD)?,
            "quality": enum_in(f, "BlrQ", None, &RADIAL_QUALITY)?,
        }),
        ("Dntr", Some(f)) if only_keys(f, &["IntE", "IntC"]) => json!({
            "eliminate": enum_in(f, "IntE", Some("IntE"), &DEINTERLACE_FIELDS)?,
            "createBy": enum_in(f, "IntC", Some("IntC"), &DEINTERLACE_FILL)?,
        }),
        ("LnsF", Some(f)) => lens_flare_params(f)?,
        ("denoise", Some(f)) => reduce_noise_params(f)?,
        // Reference stores no shape: the filter opens with the engine's default (circle) shape.
        ("shapeBlur", Some(f)) if only_keys(f, &["Rds "]) => json!({"radius": unit_in(f, "Rds ", b"#Pxl", 5.0, 1000.0)?}),
        ("Lvls", Some(f)) => levels_params(f)?,
        ("Crvs", Some(f)) => curves_params(f)?,
        ("HStr", Some(f)) => hue_saturation_params(f)?,
        ("oilPaint", Some(f)) => json!({
            "stylization": px(f, "stylization")?,
            "cleanliness": px(f, "cleanliness")?,
            "scale": px(f, "brushScale")?,
            "bristleDetail": px(f, "microBrush")?,
            "lighting": match f.get("lightingOn") { Some(Value::Boolean(b)) => *b, _ => return None },
            "angle": int(f, "LghD")?,
            "shine": px(f, "specularity")?,
        }),
        _ => return None,
    };
    Some((k.command, params))
}

// ---------- Filter Gallery ----------
//
// Filter › Filter Gallery stores its effects in a `GEfc` filter (filterID `GEfc`). The reference
// writes a single effect inline, whose settings `gallery_map.rs` maps effect by effect; other
// editors write a list (also for one effect), in application order, each with its visibility:
//
// ```text
// Fltr = GEfc { GEfk = GEft enum (the effect), <settings> }                          (inline)
// Fltr = GEfc { GEfs = [ GEfc { <settings>, GEfk = GEft enum, GELv = visible } ] }   (list)
// ```
//
// A list maps through the same per-effect table. A list with any effect the table can't read
// stays an [`UNSUPPORTED_FILTER`] with its descriptor kept verbatim.

const GALLERY_COMMAND: &str = "filter.filterGallery";

/// `filter.filterGallery` and its params for a `GEfc` filter, inline or a `GEfs` list; `None`
/// when an effect is not modelled.
fn gallery_import(item: &Descriptor, fltr: &Descriptor) -> Option<(&'static str, J)> {
    let list = match fltr.get("GEfs") {
        None => return gallery::import(item, fltr),
        Some(Value::List(list)) => list,
        Some(_) => return None,
    };
    let mut effects = Vec::with_capacity(list.len());
    let mut first = None;
    for v in list {
        let Value::Descriptor(e) = v else { return None };
        let (command, mut p) = gallery::import(item, e)?;
        let mut effect = p.get_mut("effects").and_then(J::as_array_mut).and_then(Vec::pop)?;
        effect.as_object_mut()?.insert("visible".into(), J::Bool(bool_or(e, "GELv", true)));
        effects.push(effect);
        first.get_or_insert((command, p));
    }
    let (command, mut p) = first?;
    p.as_object_mut()?.insert("effects".into(), J::Array(effects));
    Some((command, p))
}

/// The `filterFXList` item of a gallery smart filter, or `None` when `f` isn't one: one visible
/// effect inline (`gallery_map.rs`), several effects or a hidden one as a `GEfs` list.
fn gallery_export(f: &SmartFilter) -> Option<Result<Descriptor, String>> {
    let list = (f.command == GALLERY_COMMAND).then(|| f.params.get("effects").and_then(J::as_array)).flatten();
    match list {
        Some(list) if list.len() > 1 || list.iter().any(|e| e.get("visible").and_then(J::as_bool) == Some(false)) => Some(gallery_stack(f, list)),
        _ => gallery::export(f),
    }
}

/// A gallery stack as a `GEfs` list: each effect written as its one-effect item, its settings
/// object listed with `GELv`.
fn gallery_stack(f: &SmartFilter, list: &[J]) -> Result<Descriptor, String> {
    let mut first: Option<Descriptor> = None;
    let mut items = Vec::with_capacity(list.len());
    for e in list {
        let visible = e.get("visible").and_then(J::as_bool).unwrap_or(true);
        let mut one = e.clone();
        if let Some(o) = one.as_object_mut() {
            o.remove("visible");
        }
        let mut params = Map::new();
        params.insert("effects".into(), J::Array(vec![one]));
        for k in ["foreground", "background"] {
            if let Some(c) = f.params.get(k) {
                params.insert(k.into(), c.clone());
            }
        }
        let single = SmartFilter { command: f.command.clone(), params: J::Object(params), ..f.clone() };
        let item = gallery::export(&single).ok_or_else(|| "not a gallery effect".to_string())??;
        let fltr = get_desc(&item, "Fltr").cloned().ok_or("a gallery effect has no settings")?;
        items.push(Value::Descriptor(fltr.with("GELv", Value::Boolean(visible))));
        first.get_or_insert(item);
    }
    let mut d = first.ok_or("it has no effects")?;
    set(&mut d, "Fltr", Value::Descriptor(Descriptor::new(gallery::CLASS).with("GEfs", Value::List(items))));
    Ok(d)
}

/// Lowercase hex of `bytes`.
fn to_hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(H[usize::from(b >> 4)]));
        s.push(char::from(H[usize::from(b & 15)]));
    }
    s
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    let d = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    b.as_chunks::<2>().0.iter().map(|c| Some(d(c[0])? << 4 | d(c[1])?)).collect()
}

/// One `filterFXList` item → [`SmartFilter`] (an [`UNSUPPORTED_FILTER`] when not modelled).
pub fn filter_from_item(item: &Descriptor) -> SmartFilter {
    let opts = get_desc(item, "blendOptions");
    let opacity = opts.and_then(|o| px(o, "Opct")).map_or(1.0, |v| (v / 100.0).clamp(0.0, 1.0) as f32);
    let blend = opts.and_then(|o| enum_of(o, "Md  ")).and_then(crate::effects_map::blend_from_id).unwrap_or(BlendMode::Normal);
    let visible = bool_or(item, "enab", true);
    let fltr = get_desc(item, "Fltr");
    let class = fltr.map(|f| String::from_utf8_lossy(f.class_id.as_bytes()).into_owned());
    let filter_id = int(item, "filterID").unwrap_or(0);
    let class = class.or_else(|| KNOWN.iter().find(|k| k.filter_id == filter_id).map(|k| k.class.to_string()));
    let known = match class.as_deref() {
        Some(camera_raw::CLASS) => camera_raw::import_params(item).map(|p| (camera_raw::COMMAND, p)),
        Some(displace::CLASS) => displace::import_params(item).map(|p| (displace::COMMAND, p)),
        Some(perspective_warp::CLASS) => perspective_warp::import_params(item).map(|p| (perspective_warp::COMMAND, p)),
        Some(puppet::CLASS) => puppet::import_params(item).map(|p| (puppet::COMMAND, p)),
        Some(gallery::CLASS) => fltr.and_then(|f| gallery_import(item, f)),
        // A gallery effect run from its own menu item keeps its settings in a `Fltr` of its own
        // class (Spatter: `Spt `, kits 95, 100).
        c => c.and_then(|c| known_params(c, fltr, item)).or_else(|| fltr.and_then(|f| gallery::import_standalone(item, f))),
    };
    let (command, params) = match known {
        Some((c, p)) => (c.to_string(), p),
        None => {
            let name = text_of(item, "Nm  ").unwrap_or_default();
            // The stored descriptor carries neutral blending (the model's own fields replace
            // them on export), so hiding or re-blending the filter leaves its params alone.
            let mut neutral = item.clone();
            for (k, v) in &mut neutral.items {
                if k.is("blendOptions") {
                    *v = blend_options(&SmartFilter { command: String::new(), params: J::Null, blend: BlendMode::Normal, opacity: 1.0, visible: true });
                } else if k.is("enab") {
                    *v = Value::Boolean(true);
                }
            }
            (UNSUPPORTED_FILTER.to_string(), json!({"name": name.replace('&', ""), "filterID": filter_id, "psd": to_hex(&neutral.to_bytes())}))
        }
    };
    SmartFilter { command, params, blend, opacity, visible }
}

// ---------- writing ----------

fn unit(u: &[u8; 4], v: f64) -> Value {
    Value::UnitFloat { unit: *u, value: v }
}

fn rgbc(v: f64) -> Value {
    Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(v)).with("Grn ", Value::Double(v)).with("Bl  ", Value::Double(v)))
}

fn blend_options(f: &SmartFilter) -> Value {
    let opacity = if f.opacity.is_finite() { f64::from(f.opacity.clamp(0.0, 1.0)) * 100.0 } else { 100.0 };
    Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", opacity)).with("Md  ", crate::effects_map::blend_long_value(f.blend)))
}

/// Parameter keys that are bookkeeping, not filter settings.
fn is_meta(k: &str) -> bool {
    k == "layer" || k.starts_with("__")
}

fn pf(p: &J, key: &str, default: f64) -> f64 {
    p.get(key).and_then(J::as_f64).filter(|v| v.is_finite()).unwrap_or(default)
}

fn pi(p: &J, key: &str, default: f64) -> Value {
    Value::Integer(pf(p, key, default).round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
}

fn channel_ref(code: &[u8; 4]) -> Value {
    Value::Reference(vec![ReferenceItem::Enumerated {
        class: Class { name: UnicodeString::new_nul(""), class_id: Id::new("Chnl") },
        type_id: Id::new("Chnl"),
        value: Id::Code(*code),
    }])
}

/// The `Adjs` entries of a Levels or Curves filter: the composite first, then red, green, blue.
fn adjustments(p: &J, curves: bool) -> Result<Value, String> {
    let obj = p.as_object().ok_or("parameters are not an object")?;
    let allowed: &[&str] =
        if curves { &["points", "red", "green", "blue", "pencil"] } else { &["inBlack", "inWhite", "gamma", "outBlack", "outWhite", "red", "green", "blue"] };
    if let Some(k) = obj.keys().find(|k| !is_meta(k) && !allowed.contains(&k.as_str())) {
        return Err(format!("setting `{k}` has no PSD equivalent"));
    }
    let mut list = Vec::new();
    for (code, key) in CHANNELS {
        let o = if key.is_empty() { Some(p) } else { p.get(key) };
        let Some(o) = o else { continue };
        let mut a = Descriptor::new(if curves { "CrvA" } else { "LvlA" }).with("Chnl", channel_ref(code));
        if curves {
            let src = if key.is_empty() { p.get("points") } else { Some(o) };
            let Some(pts) = src.and_then(J::as_array) else { continue };
            if p.get("pencil").and_then(J::as_bool) == Some(true) {
                let map: Option<Vec<Value>> =
                    pts.iter().map(|o| o.as_f64().filter(|o| o.is_finite()).map(|o| Value::Integer(o.round().clamp(0.0, 255.0) as i32))).collect();
                a = a.with("Mpng", Value::List(map.filter(|m| m.len() == 256).ok_or("a pencil-drawn curve is not 256 output levels")?));
                list.push(Value::Descriptor(a));
                continue;
            }
            let pts: Option<Vec<Value>> = pts
                .iter()
                .map(|q| {
                    let x = q.get(0)?.as_f64().filter(|v| v.is_finite())?;
                    let y = q.get(1)?.as_f64().filter(|v| v.is_finite())?;
                    Some(Value::Descriptor(Descriptor::new("Pnt ").with("Hrzn", Value::Double(x)).with("Vrtc", Value::Double(y))))
                })
                .collect();
            a = a.with("Crv ", Value::List(pts.ok_or("a curve point is not [input, output]")?));
        } else {
            if key.is_empty() && !["inBlack", "inWhite", "gamma", "outBlack", "outWhite"].iter().any(|k| o.get(k).is_some()) {
                continue;
            }
            a = a.with("Inpt", Value::List(vec![pi(o, "inBlack", 0.0), pi(o, "inWhite", 255.0)])).with("Gmm ", Value::Double(pf(o, "gamma", 1.0)));
            if o.get("outBlack").is_some() || o.get("outWhite").is_some() {
                a = a.with("Otpt", Value::List(vec![pi(o, "outBlack", 0.0), pi(o, "outWhite", 255.0)]));
            }
        }
        list.push(Value::Descriptor(a));
    }
    Ok(Value::List(list))
}

/// Param `key` (`default` when absent or not a finite number) rounded to a `long` in `lo..=hi`.
fn long_in(p: &J, key: &str, default: f64, lo: i32, hi: i32) -> Value {
    Value::Integer(pf(p, key, default).round().clamp(f64::from(lo), f64::from(hi)) as i32)
}

/// The `Fltr` descriptor of a modelled filter (`None` = written without options).
fn fltr_for(k: &Known, p: &J) -> Result<Option<Descriptor>, String> {
    let d = Descriptor::new(k.class);
    Ok(Some(match k.class {
        "GsnB" | "boxblur" | "Mdn " | "HghP" | "Mxm " | "Mnm " => {
            if p.get("preserve").and_then(J::as_str).is_some_and(|s| s == "roundness") {
                return Err("“preserve roundness” has no PSD equivalent".into());
            }
            d.with("Rds ", unit(b"#Pxl", pf(p, "radius", 1.0)))
        }
        "MtnB" => d.with("Angl", pi(p, "angle", 0.0)).with("Dstn", unit(b"#Pxl", pf(p, "distance", 10.0))),
        "UnsM" => d.with("Amnt", unit(b"#Prc", pf(p, "amount", 50.0))).with("Rds ", unit(b"#Pxl", pf(p, "radius", 1.0))).with("Thsh", pi(p, "threshold", 0.0)),
        "AdNs" => {
            let gauss = p.get("distribution").and_then(J::as_str) == Some("gaussian");
            d.with("Dstr", Value::Enumerated { type_id: Id::new("Dstr"), value: Id::new(if gauss { "Gsn " } else { "Unfr" }) })
                .with("Nose", unit(b"#Prc", pf(p, "amount", 12.5)))
                .with("Mnch", Value::Boolean(p.get("monochromatic").and_then(J::as_bool).unwrap_or(false)))
                .with("FlRs", pi(p, "seed", 0.0))
        }
        "Msc " => d.with("ClSz", unit(b"#Pxl", pf(p, "cellSize", 10.0))),
        // Fibers keeps its seed, as Reference does (kit 100: `RndS`).
        "Fbrs" => d
            .with("Vrnc", long_in(p, "variance", 16.0, FIBERS_RANGE.0, FIBERS_RANGE.1))
            .with("Strg", long_in(p, "strength", 4.0, FIBERS_RANGE.0, FIBERS_RANGE.1))
            .with("RndS", Value::Integer(p.get("seed").and_then(J::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(0).cast_signed())),
        // Clouds store no settings and no seed; the colours go on the entry.
        "Clds" | "DfrC" => {
            if p.as_object().is_some_and(|o| o.keys().any(|k| !is_meta(k) && !matches!(k.as_str(), "foreground" | "background" | "seed"))) {
                return Err(format!("{} has no settings in PSD", k.name));
            }
            return Ok(None);
        }
        "Embs" => d.with("Angl", pi(p, "angle", 135.0)).with("Hght", pi(p, "height", 3.0)).with("Amnt", pi(p, "amount", 100.0)),
        // Reference's Mezzotint has no seed (it is random on every render), so `seed` is not saved.
        // No type or an unknown one is Fine Dots, as the engine reads it.
        "Mztn" => {
            let t = p.get("type").and_then(J::as_str).unwrap_or("fineDots");
            let code = MEZZOTINT_TYPES.iter().find(|(_, k)| *k == t).map_or("FnDt", |(c, _)| *c);
            d.with("MztT", enumv("MztT", code))
        }
        // Longs within the dialog's ranges (what the engine accepts: radius 4..127, angles ±360).
        "ClrH" => d
            .with("Rds ", long_in(p, "maxRadius", 8.0, HALFTONE_RADIUS.0, HALFTONE_RADIUS.1))
            .with("Ang1", long_in(p, "channel1", 108.0, HALFTONE_ANGLE.0, HALFTONE_ANGLE.1))
            .with("Ang2", long_in(p, "channel2", 162.0, HALFTONE_ANGLE.0, HALFTONE_ANGLE.1))
            .with("Ang3", long_in(p, "channel3", 90.0, HALFTONE_ANGLE.0, HALFTONE_ANGLE.1))
            .with("Ang4", long_in(p, "channel4", 45.0, HALFTONE_ANGLE.0, HALFTONE_ANGLE.1)),
        "Ofst" => {
            // As the engine reads it: anything but repeat / transparent wraps.
            let ours = p.get("undefinedAreas").and_then(J::as_str).unwrap_or("wrap");
            let fill = OFFSET_FILL.iter().find(|(_, o)| *o == ours).map_or("Wrp ", |(psd, _)| *psd);
            d.with("Hrzn", pi(p, "horizontal", 0.0)).with("Vrtc", pi(p, "vertical", 0.0)).with("Fl  ", enumv("FlMd", fill))
        }
        "Cstm" => {
            // The engine's identity kernel when none is given; missing cells are 0.
            let kernel = p.get("kernel").and_then(J::as_array);
            let cell = |i: usize| match kernel {
                Some(a) => a.get(i).and_then(J::as_f64).filter(|v| v.is_finite()).unwrap_or(0.0),
                None => f64::from(u8::from(i == 12)),
            };
            let m = (0..25).map(|i| whole(cell(i), CUSTOM_CELL, "a kernel value")).collect::<Result<Vec<_>, _>>()?;
            d.with("Scl ", whole(pf(p, "scale", 1.0), CUSTOM_SCALE, "Scale")?)
                .with("Ofst", whole(pf(p, "offset", 0.0), CUSTOM_OFFSET, "Offset")?)
                .with("Mtrx", Value::List(m))
        }
        // Keys and order as Reference writes them.
        "Pnch" => d.with("Amnt", pi(p, "amount", 50.0)),
        "Twrl" => d.with("Angl", pi(p, "angle", 50.0)),
        "Rple" => d.with("Amnt", pi(p, "amount", 100.0)).with("RplS", enum_out(p, "size", "medium", "RplS", &RIPPLE_SIZE)?),
        "Sphr" => d.with("Amnt", pi(p, "amount", 100.0)).with("SphM", enum_out(p, "mode", "normal", "SphM", &SPHERIZE_MODE)?),
        "Plr " => d.with("Cnvr", enum_out(p, "mode", "rectangularToPolar", "Cnvr", &POLAR_MODE)?),
        "HsbP" => {
            let input = enum_out(p, "inputMode", "rgb", "ClrS", &HSB_MODELS)?;
            d.with("Inpt", input).with("Otpt", enum_out(p, "rowOrder", "hsb", "ClrS", &HSB_MODELS)?)
        }
        "ZgZg" => d
            .with("Amnt", pi(p, "amount", 10.0))
            .with("NmbR", pi(p, "ridges", 5.0))
            .with("ZZTy", enum_out(p, "style", "pondRipples", "ZZTy", &ZIGZAG_STYLE)?),
        "Wave" => {
            let seed = p.get("seed").and_then(J::as_u64).and_then(|s| u32::try_from(s).ok()).unwrap_or(0);
            d.with("Wvtp", enum_out(p, "type", "sine", "Wvtp", &WAVE_TYPE)?)
                .with("NmbG", pi(p, "generators", 5.0))
                .with("WLMn", pi(p, "wavelengthMin", 10.0))
                .with("WLMx", pi(p, "wavelengthMax", 120.0))
                .with("AmMn", pi(p, "amplitudeMin", 5.0))
                .with("AmMx", pi(p, "amplitudeMax", 35.0))
                .with("SclH", Value::Integer(100))
                .with("SclV", Value::Integer(100))
                .with("UndA", enum_out(p, "undefinedAreas", "wrap", "UndA", &UNDEFINED_AREAS)?)
                .with("RndS", Value::Integer(seed.cast_signed()))
        }
        // The engine's defaults and ranges (it clamps the same way when rendering).
        SMART_SHARPEN => d
            .with("useLegacy", Value::Boolean(false))
            .with("Amnt", unit(b"#Prc", pf(p, "amount", 100.0).clamp(1.0, 500.0)))
            .with("Rds ", unit(b"#Pxl", pf(p, "radius", 1.0).clamp(0.1, 64.0)))
            .with("noiseReduction", unit(b"#Prc", pf(p, "reduceNoise", 10.0).clamp(0.0, 100.0)))
            .with("blur", enumv("blurType", "GsnB")),
        // Reference stores whole pixels and levels.
        "DstS" => d.with("Rds ", long_in(p, "radius", 1.0, 1, 500)).with("Thsh", long_in(p, "threshold", 0.0, 0, 255)),
        "Dfs " => d.with("Md  ", enum_out(p, "mode", "normal", "DfsM", &DIFFUSE_MODES)?),
        "TrcC" => d.with("Lvl ", long_in(p, "level", 128.0, 0, 255)).with("Edg ", enum_out(p, "edge", "lower", "CntE", &TRACE_EDGES)?),
        "Crst" => d.with("ClSz", long_in(p, "cellSize", 10.0, CELL_SIZE.0, CELL_SIZE.1)),
        "Pntl" => d.with("ClSz", long_in(p, "cellSize", 5.0, CELL_SIZE.0, CELL_SIZE.1)),
        "Wnd " => d.with("WndM", enum_out(p, "method", "wind", "WndM", &WIND_METHODS)?).with("Drct", enum_out(p, "direction", "fromRight", "Drct", &WIND_DIRECTIONS)?),
        "Extr" => d
            .with("ExtT", enum_out(p, "type", "blocks", "ExtT", &EXTRUDE_TYPES)?)
            .with("ExtS", long_in(p, "size", 30.0, EXTRUDE_SIZE.0, EXTRUDE_SIZE.1))
            .with("ExtD", long_in(p, "depth", 30.0, EXTRUDE_DEPTH.0, EXTRUDE_DEPTH.1))
            .with("ExtR", enum_out(p, "depthMode", "random", "ExtR", &EXTRUDE_DEPTHS)?)
            .with("ExtF", Value::Boolean(p.get("solidFrontFaces").and_then(J::as_bool).unwrap_or(false)))
            .with("ExtM", Value::Boolean(p.get("maskIncompleteBlocks").and_then(J::as_bool).unwrap_or(false))),
        "Tls " => d
            .with("TlNm", long_in(p, "count", 10.0, TILE_COUNT.0, TILE_COUNT.1))
            .with("TlOf", long_in(p, "maxOffset", 10.0, TILE_OFFSET.0, TILE_OFFSET.1))
            .with("FlCl", enum_out(p, "fill", "background", "FlCl", &TILE_FILLS)?),
        "surfaceBlur" => d.with("Rds ", unit(b"#Pxl", pf(p, "radius", 5.0))).with("Thsh", pi(p, "threshold", 15.0)),
        "SmrB" => d
            .with("Rds ", Value::Double(pf(p, "radius", 3.0)))
            .with("Thsh", Value::Double(pf(p, "threshold", 25.0)))
            .with("SmBQ", enum_out(p, "quality", "high", "SmBQ", &SMART_BLUR_QUALITY)?)
            .with("SmBM", enum_out(p, "mode", "normal", "SmBM", &SMART_BLUR_MODE)?),
        "RdlB" => {
            // Reference wrote no centre key for a centred blur; an off-centre one is unmeasured.
            if ["centerX", "centerY"].iter().any(|k| (pf(p, k, 0.5) - 0.5).abs() > 1e-9) {
                return Err("an off-centre Radial Blur centre is not written to PSD".into());
            }
            d.with("Amnt", pi(p, "amount", 10.0))
                .with("BlrM", enum_out(p, "method", "spin", "BlrM", &RADIAL_METHOD)?)
                .with("BlrQ", enum_out(p, "quality", "good", "BlrQ", &RADIAL_QUALITY)?)
        }
        "Dntr" => d
            .with("IntE", enum_out(p, "eliminate", "oddFields", "IntE", &DEINTERLACE_FIELDS)?)
            .with("IntC", enum_out(p, "createBy", "interpolation", "IntC", &DEINTERLACE_FILL)?),
        "LnsF" => {
            let at = |k: &str| Value::Double(pf(p, k, 0.5).clamp(FLARE_CENTRE.0, FLARE_CENTRE.1));
            d.with("Brgh", long_in(p, "brightness", 100.0, 10, 300))
                .with("FlrC", Value::Descriptor(Descriptor::new("Pnt ").with("Hrzn", at("centerX")).with("Vrtc", at("centerY"))))
                .with("Lns ", enum_out(p, "lens", "zoom", "Lns ", &LENS_TYPES)?)
        }
        // Reference keeps whole strength and detail levels.
        "denoise" => {
            let composite = Descriptor::new("channelDenoiseParams")
                .with("Chnl", channel_ref(b"Cmps"))
                .with("Amnt", long_in(p, "strength", 6.0, 0, 10))
                .with("EdgF", long_in(p, "preserveDetails", 60.0, 0, 100));
            d.with("ClNs", unit(b"#Prc", pf(p, "reduceColorNoise", 45.0).clamp(0.0, 100.0)))
                .with("Shrp", unit(b"#Prc", pf(p, "sharpenDetails", 25.0).clamp(0.0, 100.0)))
                .with("removeJPEGArtifact", Value::Boolean(p.get("removeJpegArtifact").and_then(J::as_bool).unwrap_or(false)))
                .with("channelDenoise", Value::List(vec![Value::Descriptor(composite)]))
        }
        "shapeBlur" => {
            // The shape isn't stored: only the default one survives a save.
            if p.get("shape").and_then(J::as_str).is_some_and(|s| s != "circle") {
                return Err("a Shape Blur shape other than the circle has no PSD equivalent".into());
            }
            d.with("Rds ", unit(b"#Pxl", pf(p, "radius", 10.0).clamp(5.0, 1000.0)))
        }
        "Lvls" => d.with("Adjs", adjustments(p, false)?),
        "Crvs" => d.with("Adjs", adjustments(p, true)?),
        "HStr" => hue_saturation_fltr(d, p)?,
        "oilPaint" => d
            .with("lightingOn", Value::Boolean(p.get("lighting").and_then(J::as_bool).unwrap_or(true)))
            .with("stylization", Value::Double(pf(p, "stylization", 4.0)))
            .with("brushScale", Value::Double(pf(p, "scale", 1.0)))
            .with("microBrush", Value::Double(pf(p, "bristleDetail", 5.0)))
            .with("LghD", pi(p, "angle", -60.0))
            .with("specularity", Value::Double(pf(p, "shine", 1.0)))
            .with("cleanliness", Value::Double(pf(p, "cleanliness", 5.0))),
        c if PLAIN.contains(&c) => {
            if p.as_object().is_some_and(|o| o.keys().any(|k| !is_meta(k))) {
                return Err(format!("{} has no settings in PSD", k.name));
            }
            return Ok(None);
        }
        "adaptCorrect" => {
            if p.as_object().is_some_and(|o| o.keys().any(|k| !is_meta(k))) {
                return Err("only default Shadows/Highlights settings are written to PSD".into());
            }
            return Ok(None);
        }
        _ => return Err("not a recognized filter".into()),
    }))
}

/// The `filterFXList` item for one smart filter, or why it can't be written.
pub fn item_for_filter(f: &SmartFilter) -> Result<Descriptor, String> {
    if f.command == camera_raw::COMMAND {
        let mut d = camera_raw::export_item(&f.params)?;
        set(&mut d, "blendOptions", blend_options(f));
        set(&mut d, "enab", Value::Boolean(f.visible));
        return Ok(d);
    }
    if f.command == displace::COMMAND {
        let mut d = displace::export_item(&f.params)?;
        set(&mut d, "blendOptions", blend_options(f));
        set(&mut d, "enab", Value::Boolean(f.visible));
        return Ok(d);
    }
    if let Some(d) = gallery_export(f) {
        return d;
    }
    if perspective_warp::handles(&f.command) {
        return perspective_warp::export_item(f);
    }
    if f.command == puppet::COMMAND && f.params.get(puppet::TEMPLATE_KEY).is_some() {
        let mut d = puppet::export_item(&f.params)?;
        set(&mut d, "blendOptions", blend_options(f));
        set(&mut d, "enab", Value::Boolean(f.visible));
        return Ok(d);
    }
    if f.command == UNSUPPORTED_FILTER {
        let raw = f.params.get("psd").and_then(J::as_str).and_then(from_hex).ok_or("its filter data is missing")?;
        let mut d = Descriptor::from_bytes(&raw).map_err(|e| format!("its filter data is unreadable ({e})"))?;
        set(&mut d, "blendOptions", blend_options(f));
        set(&mut d, "enab", Value::Boolean(f.visible));
        return Ok(d);
    }
    let k = known_by_command(&f.command).ok_or("this filter has no PSD equivalent")?;
    let fltr = fltr_for(k, &f.params)?;
    // Tiles, the clouds and Fibers draw with the entry's colours and Pointillize with its
    // background; the others write the defaults.
    let (foreground, background) = match k.class {
        "Tls " => (colour_rgbc(f.params.get("foreground"), 0.0)?, colour_rgbc(f.params.get("background"), 255.0)?),
        "Pntl" => (rgbc(0.0), colour_rgbc(f.params.get("background"), 255.0)?),
        "Clds" | "DfrC" | "Fbrs" => (colour_rgbc(f.params.get("foreground"), 0.0)?, colour_rgbc(f.params.get("background"), 255.0)?),
        _ => (rgbc(0.0), rgbc(255.0)),
    };
    let mut d = Descriptor::new("filterFX")
        .with("Nm  ", Value::Text(UnicodeString::new_nul(k.name)))
        .with("blendOptions", blend_options(f))
        .with("enab", Value::Boolean(f.visible))
        // Reference marks Invert as having options although it stores none
        // (storytold/photocraft@b464a334).
        .with("hasoptions", Value::Boolean(fltr.is_some() || k.class == "Invr"))
        .with("FrgC", foreground)
        .with("BckC", background);
    if let Some(x) = fltr {
        d = d.with("Fltr", Value::Descriptor(x));
    }
    Ok(d.with("filterID", Value::Integer(k.filter_id)))
}

/// Builds a `filterFX` object; filters that can't be written are left out, with a message each.
pub fn filter_fx(stack: &FilterStack, layer: &str, warnings: &mut Vec<String>) -> Descriptor {
    let mut list = Vec::new();
    for f in &stack.filters {
        match item_for_filter(f) {
            Ok(d) => list.push(Value::Descriptor(d)),
            Err(e) => warnings.push(format!("layer \"{layer}\": smart filter {} was not written to PSD: {e}", f.command)),
        }
    }
    Descriptor::new("filterFXStyle")
        .with("enab", Value::Boolean(stack.enabled))
        .with("validAtPosition", Value::Boolean(true))
        .with("filterMaskEnable", Value::Boolean(stack.mask_enabled))
        .with("filterMaskLinked", Value::Boolean(stack.mask_linked))
        .with("filterMaskExtendWithWhite", Value::Boolean(true))
        .with("filterFXList", Value::List(list))
}

/// Replaces item `key` in place, or appends it.
fn set(d: &mut Descriptor, key: &str, v: Value) {
    match d.items.iter_mut().find(|(k, _)| k.is(key)) {
        Some(e) => e.1 = v,
        None => d.items.push((Id::new(key), v)),
    }
}

/// Replaces item `key` in place, or inserts it before item `before` (appends it without one).
fn set_before(d: &mut Descriptor, key: &str, v: Value, before: &str) {
    if let Some(e) = d.items.iter_mut().find(|(k, _)| k.is(key)) {
        e.1 = v;
        return;
    }
    let at = d.items.iter().position(|(k, _)| k.is(before)).unwrap_or(d.items.len());
    d.items.insert(at, (Id::new(key), v));
}

/// Everything needed to write the placed-layer blocks of a smart object.
#[derive(Clone, Debug)]
pub struct PlacedSpec<'a> {
    pub idnt: &'a str,
    pub placed: &'a str,
    /// Source pixels → document pixels.
    pub transform: Affine,
    /// Distort / Perspective: the full projective map (row-major 3×3), overriding `transform`.
    pub perspective: Option<[f64; 9]>,
    /// Source size in pixels.
    pub size: (f64, f64),
    /// Source resolution.
    pub dpi: f64,
    pub warp: Option<&'a Warp>,
    /// `filterFX`, when the smart object has filters.
    pub filter_fx: Option<Descriptor>,
}

/// Where the frame corners land (top-left, top-right, bottom-right, bottom-left), as x, y pairs.
/// The frame is [`crate::blocks::placed_frame`] of `warp`, the warp the block stores, for an
/// affine placement (the inverse of `parse_smart`), [`crate::blocks::perspective_frame`] for a
/// projective one (as `parse_smart_perspective` reads it).
fn quad_points(s: &PlacedSpec<'_>, warp: Option<&Warp>) -> [f64; 8] {
    let (w, h) = s.size;
    let [a, b, c, d, e, f] = s.transform.m;
    let map = |x: f64, y: f64| match &s.perspective {
        Some(p) => photosplice_algo::transform::Homography(*p).apply(x, y),
        None => (a * x + c * y + e, b * x + d * y + f),
    };
    // The frame Reference maps onto the quad: the warp's control-point box for an affine
    // placement (the inverse of `parse_smart`); for a projective one a cylinder's box, else the
    // source rect.
    let [x0, y0, x1, y1] = if s.perspective.is_some() { crate::blocks::perspective_frame(warp, w, h) } else { crate::blocks::placed_frame(warp, w, h) };
    let mut out = [0.0; 8];
    for (i, (x, y)) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].into_iter().enumerate() {
        (out[2 * i], out[2 * i + 1]) = map(x, y);
    }
    out
}

/// The transform quad: the source corners (top-left, top-right, bottom-right, bottom-left).
fn quad(s: &PlacedSpec<'_>, warp: Option<&Warp>) -> Value {
    Value::List(quad_points(s, warp).into_iter().map(Value::Double).collect())
}

/// Has the placement moved from the quad a template descriptor stores (`Trnf`), framed by
/// `warp`, the warp the block stores?
fn quad_moved(template: &Descriptor, s: &PlacedSpec<'_>, warp: Option<&Warp>) -> bool {
    let Some(Value::List(pts)) = template.get("Trnf") else { return true };
    let old: Vec<f64> = pts.iter().filter_map(|v| crate::blocks::num(Some(v))).collect();
    let new = quad_points(s, warp);
    old.len() != 8 || old.iter().zip(new).any(|(a, b)| (a - b).abs() > 1e-6 * (1.0 + a.abs()))
}

fn enumv(t: &str, v: &str) -> Value {
    Value::Enumerated { type_id: Id::new(t), value: Id::new(v) }
}

/// The mesh of a split warp: a custom warp of more than one patch, which `SoLd` stores as
/// `quiltWarp` and `PlLd` can't store.
fn split_mesh(w: Option<&Warp>) -> Option<&BezierMesh> {
    w.filter(|w| w.style == WarpStyle::Custom).and_then(|w| w.mesh.as_ref()).filter(|m| m.points.len() != 16 && m.is_valid())
}

/// The warp `SoLd` stores: none, with a message, for a split warp of more patches along a side
/// than a `quiltWarp` is read with, so its corners are framed by the source rect as on reopen.
fn sold_warp<'a>(w: Option<&'a Warp>, warnings: &mut Vec<String>) -> Option<&'a Warp> {
    let too_big = split_mesh(w).is_some_and(|m| m.us.len().max(m.vs.len()) > crate::blocks::QUILT_MAX_PATCHES + 1);
    if too_big {
        warnings.push(format!("a split warp of more than {} patches along a side was written to PSD without its warp", crate::blocks::QUILT_MAX_PATCHES));
        return None;
    }
    w
}

/// The control points of a custom warp: an object array of their x and y.
fn mesh_points(m: &BezierMesh) -> Value {
    let body = Descriptor::new("rationalPoint")
        .with("Hrzn", Value::UnitFloats { unit: *b"#Pxl", values: m.points.iter().map(|p| p[0]).collect() })
        .with("Vrtc", Value::UnitFloats { unit: *b"#Pxl", values: m.points.iter().map(|p| p[1]).collect() });
    Value::ObjectArray(ObjectArray { prefix: u32::try_from(m.points.len()).unwrap_or(u32::MAX), body })
}

/// Style, bend (a cylinder's seven `warpValues` after it), distortions, axis, bounds and order:
/// the keys a `warp` and a `quiltWarp` descriptor share, in Reference's order.
fn warp_head(class: &str, w: &Warp) -> Descriptor {
    let [x0, y0, x1, y1] = w.bounds;
    let bounds = Descriptor::new("classFloatRect")
        .with("Top ", Value::Double(y0))
        .with("Left", Value::Double(x0))
        .with("Btom", Value::Double(y1))
        .with("Rght", Value::Double(x1));
    let mut d = Descriptor::new(class).with("warpStyle", enumv("warpStyle", w.style.psd_name())).with("warpValue", Value::Double(w.bend));
    if w.style == WarpStyle::Cylinder {
        d = d.with("warpValues", Value::List(w.values.iter().copied().map(Value::Double).collect()));
    }
    d.with("warpPerspective", Value::Double(w.h_distort))
        .with("warpPerspectiveOther", Value::Double(w.v_distort))
        .with("warpRotate", enumv("Ornt", if w.vertical { "Vrtc" } else { "Hrzn" }))
        .with("bounds", Value::Descriptor(bounds))
        .with("uOrder", Value::Integer(4))
        .with("vOrder", Value::Integer(4))
}

/// The `quiltWarp` descriptor of a split warp, in Reference's layout: `deformNumCols` ×
/// `deformNumRows` control points, and the patch boundaries (`quiltSliceX` / `quiltSliceY`) at
/// the knots across the warp's box. The imported `quiltWarp` (`old`) gives its own slices where
/// they still bound the mesh's patches, so their units and padding stay Reference's.
fn quilt_desc(w: &Warp, mesh: &BezierMesh, old: Option<&Descriptor>) -> Value {
    let old_env = old.and_then(|q| get_desc(q, "customEnvelopeWarp"));
    let [x0, y0, x1, y1] = w.bounds;
    let slices = |key: &str, knots: &[f64], lo: f64, hi: f64| {
        if let Some(env) = old_env
            && crate::blocks::quilt_knots(env, key, knots.len().saturating_sub(1)).as_deref() == Some(knots)
            && let Some(v) = env.get(key)
        {
            return v.clone();
        }
        let (lo, hi) = if (hi - lo).is_finite() && hi > lo { (lo, hi) } else { (0.0, 1.0) };
        let values: Vec<f64> = knots.iter().map(|u| lo + u * (hi - lo)).collect();
        let prefix = u32::try_from(values.len()).unwrap_or(u32::MAX);
        Value::ObjectArray(ObjectArray { prefix, body: Descriptor::new("UntF").with(key, Value::UnitFloats { unit: *b"#Pxl", values }) })
    };
    let envelope = Descriptor::new("customEnvelopeWarp")
        .with("quiltSliceX", slices("quiltSliceX", &mesh.us, x0, x1))
        .with("quiltSliceY", slices("quiltSliceY", &mesh.vs, y0, y1))
        .with("meshPoints", mesh_points(mesh));
    let count = |n: usize| Value::Integer(i32::try_from(n).unwrap_or(i32::MAX));
    Value::Descriptor(
        warp_head("quiltWarp", w)
            .with("deformNumRows", count(mesh.ny()))
            .with("deformNumCols", count(mesh.nx()))
            .with("customEnvelopeWarp", Value::Descriptor(envelope)),
    )
}

/// The `warp` descriptor (also the `PlLd` warp). A split warp is written as no warp: `SoLd`
/// keeps it in `quiltWarp` ([`quilt_desc`]), next to this `warpNone`, as Reference does. A
/// custom warp without a usable mesh is written as no warp, with a message.
fn warp_desc(w: Option<&Warp>, size: (f64, f64), warnings: &mut Vec<String>) -> Value {
    let none = Warp::none([0.0, 0.0, size.0, size.1]);
    let mut w = w.unwrap_or(&none).clone();
    let mesh = match (&w.style, &w.mesh) {
        (WarpStyle::Custom, Some(m)) if m.points.len() == 16 => Some(m.clone()),
        (WarpStyle::Custom, Some(m)) if m.is_valid() => {
            w = none.clone();
            None
        }
        (WarpStyle::Custom, _) => {
            warnings.push("a custom warp without a valid mesh was written to PSD without its warp".into());
            w = none.clone();
            None
        }
        _ => None,
    };
    let mut d = warp_head("warp", &w);
    if let Some(m) = mesh {
        d = d.with("customEnvelopeWarp", Value::Descriptor(Descriptor::new("customEnvelopeWarp").with("meshPoints", mesh_points(&m))));
    }
    Value::Descriptor(d)
}

fn ratio(n: i32, d: i32) -> Value {
    Value::Descriptor(Descriptor::new("null").with("numerator", Value::Integer(n)).with("denominator", Value::Integer(d)))
}

fn pad4(mut v: Vec<u8>) -> Vec<u8> {
    while !v.len().is_multiple_of(4) {
        v.push(0);
    }
    v
}

/// `SoLd` block data. With `template` (the imported descriptor) every key it has is kept and only
/// the placed id (for a duplicate), transform (when it moved), warp and filter stack are rewritten;
/// otherwise a fresh descriptor in Reference's key order. A split warp goes in `quiltWarp`.
pub fn sold_bytes(template: Option<&Descriptor>, s: &PlacedSpec<'_>, warnings: &mut Vec<String>) -> Vec<u8> {
    let stored = sold_warp(s.warp, warnings);
    let warp = warp_desc(stored, s.size, warnings);
    let split = stored.zip(split_mesh(stored));
    let d = match template {
        Some(t) => {
            let mut d = t.clone();
            if text_of(t, "placed").as_deref() != Some(s.placed) {
                set(&mut d, "placed", Value::Text(UnicodeString::new_nul(s.placed)));
            }
            if quad_moved(t, s, stored) {
                set(&mut d, "Trnf", quad(s, stored));
                set(&mut d, "nonAffineTransform", quad(s, stored));
            }
            // The file's warp stays while it still reads as the warp `warp` stores (none beside a
            // split warp's `quiltWarp`): one the model can't hold survived a move only as "no
            // warp" before.
            let same_warp = get_desc(t, "warp").is_some_and(|w| match split {
                Some(_) => crate::blocks::warp_of(w) == Some(None),
                None => crate::blocks::warp_from_desc(w).as_ref() == stored,
            });
            if !same_warp {
                set(&mut d, "warp", warp);
            }
            // `quiltWarp` is read before `warp`, so the imported one stays only while it still
            // says what the layer's warp is (unchanged, or unreadable while the layer has none);
            // otherwise it is rewritten, or dropped for a warp that isn't split.
            let old = get_desc(t, "quiltWarp");
            let kept = old.is_some_and(|q| match crate::blocks::warp_of(q) {
                Some(w) => w.as_ref() == stored,
                None => s.warp.is_none(),
            });
            if !kept {
                match split {
                    Some((w, m)) => set_before(&mut d, "quiltWarp", quilt_desc(w, m, old), "warp"),
                    None => d.items.retain(|(k, _)| !k.is("quiltWarp")),
                }
            }
            match &s.filter_fx {
                Some(fx) => set(&mut d, "filterFX", Value::Descriptor(fx.clone())),
                None => d.items.retain(|(k, _)| !k.is("filterFX")),
            }
            d
        }
        None => {
            let mut d = Descriptor::new("null")
                .with("Idnt", Value::Text(UnicodeString::new_nul(s.idnt)))
                .with("placed", Value::Text(UnicodeString::new_nul(s.placed)))
                .with("PgNm", Value::Integer(1))
                .with("totalPages", Value::Integer(1))
                .with("Crop", Value::Integer(1))
                .with("frameStep", ratio(0, 600))
                .with("duration", ratio(0, 600))
                .with("frameCount", Value::Integer(1))
                .with("Annt", Value::Integer(16))
                .with("Type", Value::Integer(2))
                .with("Trnf", quad(s, stored))
                .with("nonAffineTransform", quad(s, stored));
            if let Some((w, m)) = split {
                d = d.with("quiltWarp", quilt_desc(w, m, None));
            }
            let mut d = d
                .with("warp", warp)
                .with("Sz  ", Value::Descriptor(Descriptor::new("Pnt ").with("Wdth", Value::Double(s.size.0)).with("Hght", Value::Double(s.size.1))))
                .with("Rslt", unit(b"#Rsl", s.dpi));
            if let Some(fx) = &s.filter_fx {
                d = d.with("filterFX", Value::Descriptor(fx.clone()));
            }
            d.with("comp", Value::Integer(-1))
                .with("compInfo", Value::Descriptor(Descriptor::new("null").with("compID", Value::Integer(-1)).with("originalCompID", Value::Integer(-1))))
        }
    };
    let mut out = b"soLD".to_vec();
    out.extend_from_slice(&4u32.to_be_bytes());
    out.extend(VersionedDescriptor::new(d).to_bytes());
    pad4(out)
}

/// `PlLd` block data (`plcL` version 3): the legacy placed-layer record Reference writes next to
/// `SoLd`. Its warp is the one `sold` (the `SoLd` data written beside it) carries, so a warp kept
/// from the file (one the model can't hold) is not reset to none here. It has no split warp: it
/// stores none, its corners framed by the source rect.
pub fn plld_bytes(s: &PlacedSpec<'_>, sold: &[u8], warnings: &mut Vec<String>) -> Vec<u8> {
    let warp = s.warp.filter(|_| split_mesh(s.warp).is_none());
    let mut out = b"plcL".to_vec();
    out.extend_from_slice(&3u32.to_be_bytes());
    let id = s.idnt.as_bytes();
    let n = id.len().min(255);
    out.push(n as u8);
    out.extend_from_slice(&id[..n]);
    for v in [1i32, 1, 16, 2] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    if let Value::List(q) = quad(s, warp) {
        for v in q {
            if let Value::Double(x) = v {
                out.extend_from_slice(&x.to_be_bytes());
            }
        }
    }
    out.extend_from_slice(&0u32.to_be_bytes());
    let kept = sold_descriptor(sold).and_then(|d| get_desc(&d, "warp").cloned());
    let w = match kept {
        Some(w) => w,
        None => {
            let Value::Descriptor(w) = warp_desc(warp, s.size, warnings) else { return pad4(out) };
            w
        }
    };
    out.extend(VersionedDescriptor::new(w).to_bytes());
    pad4(out)
}

/// The source size a `soLD` descriptor stores (`Sz  `).
pub fn stored_size(d: &Descriptor) -> Option<(f64, f64)> {
    let sz = get_desc(d, "Sz  ")?;
    Some((num(sz.get("Wdth"))?, num(sz.get("Hght"))?)).filter(|(w, h)| *w > 0.0 && *h > 0.0)
}

// ---------- the filter mask (`FEid`) ----------

/// The filter mask stored in an `FEid` item, in document coordinates and white beyond its bounds
/// (`filterMaskExtendWithWhite`), as a grayscale mask of `sample` depth. `Ok(None)` when the
/// item has no mask or it is all white (no mask); `Err` when it can't be decoded.
pub fn mask_from_item(item: &FilterEffectsItem, sample: SampleType, stack: &FilterStack) -> Result<Option<LayerMask>, String> {
    if item.mask.is_none() {
        return Ok(None);
    }
    let (rect, plane) = item.decoded_mask().ok_or("the smart filter mask could not be decoded")?;
    if item.depth != u32::from(crate::pixels::psd_depth(sample)) {
        return Err(format!("the smart filter mask is {}-bit in a {:?} document", item.depth, sample));
    }
    let (w, h) = rect.size().map_err(|e| e.to_string())?;
    let fmt = PixelFormat::new(ColorMode::Grayscale, sample, false);
    let mut surface = Surface::with_default(fmt, &[1.0]);
    let n = w.checked_mul(h).ok_or("the smart filter mask is too large")?;
    let bytes = crate::pixels::interleave(&[Some(&plane)], &[crate::pixels::zero_sample(sample)], n, sample, &[false]);
    surface.write_interleaved(GeomRect::new(rect.left, rect.top, rect.right, rect.bottom), &bytes);
    surface.prune();
    if surface.content_bounds().is_empty() {
        return Ok(None);
    }
    Ok(Some(LayerMask { surface, enabled: stack.mask_enabled, linked: stack.mask_linked, density: 1.0, feather: 0.0 }))
}

/// The unfiltered pixels an `FEid` item caches (the smart object's placed content before its
/// filters; inverse of [`feid_item`]), in the document format `fmt`. `None` when the item holds
/// no image, its depth isn't the document's, or a plane doesn't decode.
pub fn unfiltered_from_item(item: &FilterEffectsItem, fmt: PixelFormat) -> Option<Surface> {
    let cc = fmt.mode.color_channels();
    let (w, h) = item.rect.size().ok()?;
    let depth = crate::pixels::psd_depth(fmt.sample);
    if w == 0 || h == 0 || item.depth != u32::from(depth) {
        return None;
    }
    let n = w.checked_mul(h)?;
    let plane = |slot: usize| item.slots.get(slot).and_then(Option::as_ref).and_then(|p| p.decode(w, h, depth).ok());
    let mut planes = Vec::with_capacity(cc + 1);
    for c in 0..cc {
        planes.push(Some(plane(c)?));
    }
    planes.push(plane(25));
    let refs: Vec<Option<&[u8]>> = planes.iter().map(|p| p.as_deref()).collect();
    let mut fill: Vec<Vec<u8>> = vec![crate::pixels::zero_sample(fmt.sample); cc];
    fill.push(crate::pixels::max_sample(fmt.sample));
    let mut invert = vec![fmt.mode == ColorMode::Cmyk; cc];
    invert.push(false);
    let mut bytes = crate::pixels::interleave(&refs, &fill, n, fmt.sample, &invert);
    if fmt.mode == ColorMode::Lab && fmt.sample == SampleType::U16 {
        crate::pixels::lab16_chroma(&mut bytes, cc + 1, true);
    }
    let r = item.rect;
    let mut s = Surface::from_interleaved(fmt, GeomRect::new(r.left, r.top, r.right, r.bottom), &bytes);
    s.prune();
    Some(s)
}

/// What Photoshop shows of a smart object with a filter mask: its `unfiltered` content and the
/// `filtered` result mixed by the mask (premultiplied, straight-alpha surfaces). Photoshop keeps
/// the layer's own pixels as the unmasked filter result and mixes at display time (Photoshop
/// corpus smart-filters/sf-filter-mask-*.psd).
pub fn filter_mask_mix(unfiltered: &Surface, filtered: &Surface, mask: &LayerMask) -> Surface {
    mask_combine(unfiltered, filtered, mask, false)
}

/// Inverse of [`filter_mask_mix`]: the unmasked filter result a `mixed` surface came from, as a
/// PSD stores a smart object with a filter mask. Where the mask hides the filter entirely the
/// mixed pixels are kept (Photoshop shows the unfiltered content there whatever is stored).
pub fn filter_mask_unmix(unfiltered: &Surface, mixed: &Surface, mask: &LayerMask) -> Surface {
    mask_combine(unfiltered, mixed, mask, true)
}

fn mask_combine(base: &Surface, other: &Surface, mask: &LayerMask, inverse: bool) -> Surface {
    let fmt = other.format();
    let base = if base.format() == fmt { std::borrow::Cow::Borrowed(base) } else { std::borrow::Cow::Owned(base.convert(fmt)) };
    let area = base.content_bounds().union(&other.content_bounds());
    let mut out = other.clone();
    if area.is_empty() {
        return out;
    }
    let n = fmt.channels();
    let (b, f) = (base.read_region(area), other.read_region(area));
    let mut k = Vec::new();
    mask.values_into(area, &mut k);
    let mut o = vec![0.0f32; b.len()];
    // mixed = base + m·(filtered − base), premultiplied; the inverse solves for `filtered`.
    let solve = |b: f32, x: f32, m: f32| if inverse { if m > 1e-3 { b + (x - b) / m } else { x } } else { b + (x - b) * m };
    for (i, ((bp, fp), op)) in b.chunks_exact(n).zip(f.chunks_exact(n)).zip(o.chunks_exact_mut(n)).enumerate() {
        let m = k.get(i).copied().unwrap_or(1.0).clamp(0.0, 1.0);
        if !fmt.alpha {
            for c in 0..n {
                op[c] = solve(bp[c], fp[c], m).clamp(0.0, 1.0);
            }
            continue;
        }
        let a = n - 1;
        let oa = solve(bp[a], fp[a], m).clamp(0.0, 1.0);
        op[a] = oa;
        for c in 0..a {
            let pm = solve(bp[c] * bp[a], fp[c] * fp[a], m);
            op[c] = if oa > 0.0 { (pm / oa).clamp(0.0, 1.0) } else { 0.0 };
        }
    }
    out.write_region(area, &o);
    out.prune();
    out
}

/// An `FEid` item for a smart object with filters: the unfiltered placed pixels Photoshop
/// filters from (colour channels from slot 0, transparency in the last slot; in the document's
/// pixel format, CMYK inverted as in layer channels) and the filter mask over `bounds` (white
/// when `mask` is `None`). Photoshop needs the planes: re-rendering the filters of an item
/// without them crashes it. `None` when there are no unfiltered pixels.
pub fn feid_item(placed: &str, unfiltered: &Surface, mask: Option<&LayerMask>, bounds: GeomRect, doc_fmt: PixelFormat) -> Option<FilterEffectsItem> {
    let sample = doc_fmt.sample;
    let px = if unfiltered.format() == doc_fmt { unfiltered.clone() } else { unfiltered.convert(doc_fmt) };
    let content = px.content_bounds();
    if content.is_empty() {
        return None;
    }
    // Over the whole area the filters may draw into: Photoshop clips the filtered result to these
    // planes, so the content bounds alone would cut blurs off at the source's edge.
    let r = content.union(&bounds);
    let cc = doc_fmt.mode.color_channels();
    let depth = crate::pixels::psd_depth(sample);
    let compression = if sample == SampleType::F32 { Compression::ZipPrediction } else { Compression::Rle };
    let encode = |plane: &[u8], w: usize, h: usize| {
        EffectsPlane::encode(compression, plane, w, h, depth)
            .or_else(|_| EffectsPlane::encode(Compression::Raw, plane, w, h, depth))
            .unwrap_or(EffectsPlane { compression: Compression::Raw, data: plane.to_vec() })
    };
    let mut invert = vec![doc_fmt.mode == ColorMode::Cmyk; cc];
    invert.push(false);
    // Fully transparent pixels carry white, as in Photoshop's own cache: filters that look at
    // colour regardless of alpha (Shadows/Highlights) read it.
    let mut vals = px.read_region(r);
    let white = photosplice_raster::from_rgba(&doc_fmt, [1.0, 1.0, 1.0, 1.0]);
    for p in vals.chunks_exact_mut(cc + 1) {
        if p[cc] <= 0.0 {
            p[..cc].copy_from_slice(&white[..cc]);
        }
    }
    let mut filled = Surface::new(doc_fmt);
    filled.write_region(r, &vals);
    drop(vals);
    let mut bytes = filled.to_interleaved(r);
    if doc_fmt.mode == ColorMode::Lab && sample == SampleType::U16 {
        // 16-bit Lab a*/b* in Photoshop's scale, as in layer channels.
        crate::pixels::lab16_chroma(&mut bytes, cc + 1, false);
    }
    let planes = crate::pixels::deinterleave(&bytes, cc + 1, sample, &invert);
    let (w, h) = (r.width() as usize, r.height() as usize);
    let mut slots = vec![None; 26];
    for (i, p) in planes.iter().enumerate() {
        let slot = if i == cc { 25 } else { i };
        if let Some(s) = slots.get_mut(slot) {
            *s = Some(encode(p, w, h));
        }
    }
    let mut item = filter_mask_item(placed, mask, bounds, sample);
    item.rect = PsdRect { top: r.y0, left: r.x0, bottom: r.y1, right: r.x1 };
    item.slots = slots;
    Some(item)
}

fn filter_mask_item(placed: &str, mask: Option<&LayerMask>, bounds: GeomRect, sample: SampleType) -> FilterEffectsItem {
    let fmt = PixelFormat::new(ColorMode::Grayscale, sample, false);
    let area = match mask {
        Some(m) => m.surface.content_bounds().union(&bounds),
        None => bounds,
    };
    let area = if area.is_empty() { GeomRect::new(0, 0, 1, 1) } else { area };
    let rect = PsdRect { top: area.y0, left: area.x0, bottom: area.y1, right: area.x1 };
    let (w, h) = (area.width() as usize, area.height() as usize);
    let plane = match mask {
        Some(m) => {
            let s = if m.surface.format() == fmt { m.surface.clone() } else { m.surface.convert(fmt) };
            crate::pixels::deinterleave(&s.to_interleaved(area), 1, sample, &[false]).into_iter().next().unwrap_or_default()
        }
        None => {
            let mut white = Vec::with_capacity(w * h * sample.bytes());
            for _ in 0..w * h {
                crate::pixels::encode_be(1.0, sample, &mut white);
            }
            white
        }
    };
    let depth = crate::pixels::psd_depth(sample);
    let compression = if sample == SampleType::F32 { Compression::ZipPrediction } else { Compression::Rle };
    let plane = EffectsPlane::encode(compression, &plane, w, h, depth)
        .or_else(|_| EffectsPlane::encode(Compression::Raw, &plane, w, h, depth))
        .unwrap_or(EffectsPlane { compression: Compression::Raw, data: plane });
    FilterEffectsItem { id: placed.to_string(), version: 1, rect, depth: u32::from(depth), max_channels: 24, slots: vec![None; 26], mask: Some((rect, plane)) }
}

/// A deterministic uuid-shaped id (8-4-4-4-12 hex digits) derived from `seed`.
pub fn uuid_from(seed: &[u8]) -> String {
    let h = blake3::hash(seed);
    let x = to_hex(&h.as_bytes()[..16]);
    format!("{}-{}-{}-{}-{}", &x[..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Trnf` is the image of a custom warp's control-point box, which may spill past the source:
    /// export and import are each other's inverse, so a spilled mesh comes back with the same
    /// transform and the quad Reference expects (storytold/photocraft@5ed75876).
    #[test]
    fn warp_control_box_quad_round_trips() {
        use photosplice_geom::warp::{BezierMesh, WarpStyle};
        let mut mesh = BezierMesh::identity([0.0, 0.0, 50.0, 25.0], 1, 1);
        mesh.points[0] = [-10.0, -5.0];
        mesh.points[15] = [60.0, 25.0];
        let mut warp = Warp::preset(WarpStyle::Custom, 0.0, [0.0, 0.0, 50.0, 25.0]);
        warp.mesh = Some(mesh);
        let transform = Affine { m: [2.0, 0.0, 0.0, 2.0, 120.0, 210.0] };
        let spec = PlacedSpec { idnt: "i", placed: "p", transform, perspective: None, size: (50.0, 25.0), dpi: 72.0, warp: Some(&warp), filter_fx: None };
        let sold = sold_bytes(None, &spec, &mut Vec::new());
        let p = parse_sold(&sold).expect("parses");
        let Some(Value::List(q)) = p.descriptor.get("Trnf") else { panic!("no Trnf") };
        let q: Vec<f64> = q.iter().filter_map(|v| if let Value::Double(d) = v { Some(*d) } else { None }).collect();
        assert_eq!(q, [100.0, 200.0, 240.0, 200.0, 240.0, 260.0, 100.0, 260.0]);
        assert_eq!(p.transform, transform);
        assert!(!quad_moved(&p.descriptor, &spec, spec.warp));
    }

    fn count(hay: &[u8], needle: &[u8]) -> usize {
        hay.windows(needle.len()).filter(|w| *w == needle).count()
    }

    /// A freshly built placed layer writes `warp` (key and class) as a length-4 string, as
    /// Photoshop does; the code form is a different key to Photoshop.
    #[test]
    fn fresh_placed_warp_is_a_string_id() {
        let spec =
            PlacedSpec { idnt: "id", placed: "id", transform: Affine::IDENTITY, perspective: None, size: (10.0, 10.0), dpi: 72.0, warp: None, filter_fx: None };
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &spec, &mut warnings);
        let plld = plld_bytes(&spec, &sold, &mut warnings);
        // `SoLd`: the `warp` key and the warp descriptor's class; `PlLd`: the descriptor's class.
        for (bytes, n) in [(&sold, 2), (&plld, 1)] {
            assert_eq!(count(bytes, b"\0\0\0\x04warp"), n);
            assert_eq!(count(bytes, b"\0\0\0\0warp"), 0);
        }
        let d = sold_descriptor(&sold).unwrap();
        assert!(matches!(d.get("warp"), Some(Value::Descriptor(w)) if w.class_id == Id::Str(b"warp".to_vec())));
    }

    fn sf(command: &str, params: J) -> SmartFilter {
        SmartFilter { command: command.into(), params, blend: BlendMode::Normal, opacity: 1.0, visible: true }
    }

    #[test]
    fn modelled_filters_round_trip() {
        let filters = vec![
            sf("filter.blur.gaussianBlur", json!({"radius": 4.0})),
            sf("filter.blur.boxBlur", json!({"radius": 5.0})),
            sf("filter.blur.motionBlur", json!({"angle": -20, "distance": 10.0})),
            sf("filter.sharpen.unsharpMask", json!({"amount": 150.0, "radius": 2.0, "threshold": 0})),
            sf("filter.noise.addNoise", json!({"amount": 12.0, "distribution": "uniform", "monochromatic": false, "seed": 1234})),
            sf("filter.noise.median", json!({"radius": 3.0})),
            sf("filter.other.highPass", json!({"radius": 3.0})),
            sf("filter.other.maximum", json!({"radius": 2.0})),
            sf("filter.other.minimum", json!({"radius": 2.0})),
            sf("filter.pixelate.mosaic", json!({"cellSize": 8.0})),
            sf("filter.stylize.emboss", json!({"angle": 135, "height": 3, "amount": 100})),
            sf("image.adjustments.levels", json!({"inBlack": 20, "inWhite": 220, "gamma": 1.4, "red": {"inBlack": 0, "inWhite": 255, "gamma": 0.8}})),
            sf("image.adjustments.curves", json!({"points": [[0.0, 0.0], [64.0, 40.0], [255.0, 255.0]], "blue": [[0.0, 20.0], [255.0, 235.0]]})),
            sf("image.adjustments.shadowsHighlights", json!({})),
            // A pencil-drawn curve: 256 output levels (`Mpng`).
            sf("image.adjustments.curves", json!({"pencil": true, "points": (0..256).rev().collect::<Vec<i32>>()})),
            sf("image.adjustments.hueSaturation", json!({"colorize": false, "hue": 20, "saturation": -100, "lightness": 5, "reds": {"hue": 10, "saturation": 30, "lightness": 0, "range": [315, 345, 15, 45]}})),
            sf("image.adjustments.hueSaturation", json!({"colorize": true, "hue": 200, "saturation": 25, "lightness": 0})),
            sf("filter.stylize.oilPaint", json!({"stylization": 1.2, "cleanliness": 10.0, "scale": 10.0, "bristleDetail": 10.0, "lighting": false, "angle": -60, "shine": 0.0})),
            sf("image.adjustments.invert", json!({})),
            sf("filter.sharpen.sharpen", json!({})),
            sf("filter.sharpen.sharpenMore", json!({})),
            sf("filter.sharpen.sharpenEdges", json!({})),
            sf("filter.blur.blur", json!({})),
            sf("filter.blur.blurMore", json!({})),
            sf("filter.noise.despeckle", json!({})),
            sf("filter.stylize.findEdges", json!({})),
            sf("filter.pixelate.facet", json!({})),
            sf("filter.pixelate.fragment", json!({})),
            sf("filter.stylize.solarize", json!({})),
            sf("filter.pixelate.mezzotint", json!({"type": "mediumStrokes"})),
            sf("filter.pixelate.colorHalftone", json!({"maxRadius": 6, "channel1": 10, "channel2": 20, "channel3": 30, "channel4": 40})),
            sf("filter.other.offset", json!({"horizontal": 12, "vertical": -7, "undefinedAreas": "transparent"})),
            sf("filter.other.custom", json!({"kernel": SHARPEN, "scale": 1, "offset": 0})),
            sf("filter.distort.pinch", json!({"amount": -28})),
            sf("filter.distort.polarCoordinates", json!({"mode": "rectangularToPolar"})),
            sf("filter.other.hsbHsl", json!({"inputMode": "hsl", "rowOrder": "rgb"})),
            sf("filter.distort.ripple", json!({"amount": 250, "size": "small"})),
            sf("filter.distort.spherize", json!({"amount": 60, "mode": "verticalOnly"})),
            sf("filter.distort.twirl", json!({"angle": -355})),
            sf(
                "filter.distort.wave",
                json!({"type": "square", "generators": 3, "wavelengthMin": 20, "wavelengthMax": 90, "amplitudeMin": 4, "amplitudeMax": 30,
                       "undefinedAreas": "repeat", "seed": 4_000_000_000u32}),
            ),
            sf("filter.distort.zigZag", json!({"amount": 30, "ridges": 7, "style": "aroundCenter"})),
            sf("image.adjustments.invert", json!({})),
            sf("filter.sharpen.smartSharpen", json!({"amount": 120.0, "radius": 2.5, "reduceNoise": 5.0})),
            sf("filter.noise.dustAndScratches", json!({"radius": 4, "threshold": 20})),
            sf("filter.stylize.diffuse", json!({"mode": "normal"})),
            sf("filter.stylize.diffuse", json!({"mode": "darkenOnly"})),
            sf("filter.stylize.diffuse", json!({"mode": "lightenOnly"})),
            sf("filter.stylize.diffuse", json!({"mode": "anisotropic"})),
            sf("filter.stylize.traceContour", json!({"level": 60, "edge": "lower"})),
            sf("filter.stylize.traceContour", json!({"level": 128, "edge": "upper"})),
            sf("filter.stylize.traceContour", json!({"level": 0, "edge": "upper"})),
            sf("filter.stylize.traceContour", json!({"level": 255, "edge": "lower"})),
            sf("filter.pixelate.crystallize", json!({"cellSize": 10})),
            sf("filter.pixelate.crystallize", json!({"cellSize": 3})),
            sf("filter.pixelate.crystallize", json!({"cellSize": 300})),
            sf("filter.pixelate.pointillize", json!({"cellSize": 7, "background": [1.0, 1.0, 1.0, 1.0]})),
            sf("filter.pixelate.pointillize", json!({"cellSize": 300, "background": [0.0, 0.5, 1.0, 1.0]})),
            sf("filter.blur.surfaceBlur", json!({"radius": 12.0, "threshold": 40})),
            sf("filter.blur.smartBlur", json!({"radius": 5.0, "threshold": 25.0, "quality": "high", "mode": "normal"})),
            sf("filter.blur.smartBlur", json!({"radius": 3.0, "threshold": 30.0, "quality": "medium", "mode": "overlayEdge"})),
            sf("filter.blur.smartBlur", json!({"radius": 0.5, "threshold": 0.1, "quality": "low", "mode": "edgeOnly"})),
            sf("filter.blur.radialBlur", json!({"amount": 10, "method": "spin", "quality": "draft"})),
            sf("filter.blur.radialBlur", json!({"amount": 20, "method": "zoom", "quality": "good"})),
            sf("filter.blur.radialBlur", json!({"amount": 100, "method": "spin", "quality": "best"})),
        ];
        for mut f in filters.into_iter().chain(wind_extrude_tiles_settings()) {
            f.blend = BlendMode::Overlay;
            f.opacity = 0.75;
            f.visible = false;
            let d = item_for_filter(&f).unwrap();
            let bytes = d.to_bytes();
            let back = filter_from_item(&Descriptor::from_bytes(&bytes).unwrap());
            assert_eq!(back, f, "{}", f.command);
        }
    }

    /// Reference writes a filter without settings as its name and `filterID` alone (watercolor
    /// portrait template: Invert, Sharpen More); they read as our commands.
    #[test]
    fn filters_without_settings_read_from_their_id() {
        for (id, command) in [(b"Invr", "image.adjustments.invert"), (b"ShrM", "filter.sharpen.sharpenMore")] {
            let item = Descriptor::new("filterFX")
                .with("Nm  ", Value::Text(UnicodeString::new_nul("x")))
                .with("enab", Value::Boolean(true))
                .with("filterID", Value::Integer(code(id)));
            let f = filter_from_item(&item);
            assert_eq!((f.command.as_str(), &f.params), (command, &json!({})));
        }
        // Settings on a filter that has none can't be written.
        assert!(item_for_filter(&sf("image.adjustments.invert", json!({"amount": 2}))).is_err());
    }

    /// The `Fltr` descriptors Reference 27 wrote for these filters (one smart object each, saved as
    /// PSD and read back), with the settings PhotoSplice reads from them.
    const REFERENCE_FLTR: [(&str, &str, &str); 6] = [
        ("filter.distort.pinch", r#"{"amount":-28}"#, "0000000600500069006e00630068000000000000506e63680000000100000000416d6e746c6f6e67ffffffe4"),
        ("filter.distort.twirl", r#"{"angle":-355}"#, "000000060054007700690072006c0000000000005477726c0000000100000000416e676c6c6f6e67fffffe9d"),
        (
            "filter.distort.ripple",
            r#"{"amount":-273,"size":"large"}"#,
            "000000070052006900700070006c006500000000000052706c650000000200000000416d6e746c6f6e67fffffeef0000000052706c53656e756d0000000052706c53000000004c726720",
        ),
        (
            "filter.distort.spherize",
            r#"{"amount":-1,"mode":"horizontalOnly"}"#,
            "00000009005300700068006500720069007a0065000000000000537068720000000200000000416d6e746c6f6e67ffffffff000000005370684d656e756d000000005370684d0000000048727a4f",
        ),
        (
            "filter.distort.polarCoordinates",
            r#"{"mode":"polarToRectangular"}"#,
            "000000120050006f006c0061007200200043006f006f007200640069006e0061007400650073000000000000506c72200000000100000000436e7672656e756d00000000436e767200000000506c7252",
        ),
        (
            "filter.distort.zigZag",
            r#"{"amount":-42,"ridges":11,"style":"pondRipples"}"#,
            "00000007005a00690067005a006100670000000000005a675a670000000300000000416d6e746c6f6e67ffffffd6000000004e6d62526c6f6e670000000b000000005a5a5479656e756d000000005a5a547900000000506e6452",
        ),
    ];

    /// Reference's Wave with Scale 100% / 28%: our Wave has no Scale.
    const REFERENCE_WAVE: &str = "000000050057006100760065000000000000576176650000000a0000000057767470656e756d00000000577674700000000057765472000000004e6d62476c6f6e670000014c00000000574c4d6e6c6f6e67000000d500000000574c4d786c6f6e67000000d600000000416d4d6e6c6f6e67000000f000000000416d4d786c6f6e67000000f10000000053636c486c6f6e67000000640000000053636c566c6f6e670000001c00000000556e6441656e756d00000000556e6441000000005772704100000000526e64536c6f6e670013624a";

    fn reference_item(fltr: Descriptor) -> Descriptor {
        let id = code(fltr.class_id.as_bytes().try_into().unwrap());
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("from Reference")))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "normal"))))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(id))
    }

    /// Distort smart filters from a Reference file open as their PhotoSplice filters, and the ones
    /// PhotoSplice writes carry the same settings, keys and order as Reference's.
    #[test]
    fn reference_distort_filters_read_and_write_like_reference() {
        for (command, params, hex) in REFERENCE_FLTR {
            let ps = Descriptor::from_bytes(&from_hex(hex).unwrap()).unwrap();
            let f = filter_from_item(&reference_item(ps.clone()));
            let want: J = serde_json::from_str(params).unwrap();
            assert_eq!((f.command.as_str(), &f.params), (command, &want), "{command}");
            let ours = match item_for_filter(&f).unwrap().get("Fltr") {
                Some(Value::Descriptor(d)) => d.clone(),
                other => panic!("{command}: no Fltr ({other:?})"),
            };
            assert_eq!((&ours.class_id, &ours.items), (&ps.class_id, &ps.items), "{command}: same keys, values and order");
        }
        // A scaled wave can't be modelled, so it stays Reference's, unchanged.
        let wave = Descriptor::from_bytes(&from_hex(REFERENCE_WAVE).unwrap()).unwrap();
        let item = reference_item(wave);
        let f = filter_from_item(&item);
        assert_eq!(f.command, UNSUPPORTED_FILTER);
        assert_eq!(item_for_filter(&f).unwrap().get("Fltr"), item.get("Fltr"));
        // Unscaled, it opens as our Wave (Triangle, the other settings as stored).
        let mut unscaled = match item.get("Fltr") {
            Some(Value::Descriptor(d)) => d.clone(),
            other => panic!("wave: no Fltr ({other:?})"),
        };
        set(&mut unscaled, "SclV", Value::Integer(100));
        let f = filter_from_item(&reference_item(unscaled.clone()));
        assert_eq!(
            (f.command.as_str(), &f.params),
            (
                "filter.distort.wave",
                &json!({"type": "triangle", "generators": 332, "wavelengthMin": 213, "wavelengthMax": 214, "amplitudeMin": 240, "amplitudeMax": 241,
                        "undefinedAreas": "wrap", "seed": 1270346})
            )
        );
        // The same keys, values and order (Reference also names the descriptor; we leave it unnamed).
        let Some(Value::Descriptor(ours)) = item_for_filter(&f).unwrap().get("Fltr").cloned() else { panic!("no Fltr") };
        assert_eq!((&ours.class_id, &ours.items), (&unscaled.class_id, &unscaled.items));
    }

    /// HSB/HSL (Other) as Reference 2027 saves it on a smart object (kit 102): `HsbP` with Input
    /// Mode and Row Order as `ClrS` enums, opened as ours and written back byte for byte.
    #[test]
    fn hsb_hsl_reads_and_writes_like_reference() {
        const HEAD: &str = "00000008004800530042002f00480053004c000000000000487362500000000200000000496e7074656e756d00000000436c7253";
        const MID: &str = "000000004f747074656e756d00000000436c7253";
        let model = |m: &str| match m {
            "rgb" => "0000000052474243",
            "hsb" => "000000004853426c",
            _ => "0000000048534c43",
        };
        for (input, output) in [("rgb", "hsb"), ("rgb", "hsl"), ("hsb", "rgb"), ("hsl", "rgb")] {
            let ps = Descriptor::from_bytes(&from_hex(&format!("{HEAD}{}{MID}{}", model(input), model(output))).unwrap()).unwrap();
            let f = filter_from_item(&reference_item(ps.clone()));
            assert_eq!((f.command.as_str(), &f.params), ("filter.other.hsbHsl", &json!({"inputMode": input, "rowOrder": output})));
            let Some(Value::Descriptor(ours)) = item_for_filter(&f).unwrap().get("Fltr").cloned() else { panic!("no Fltr") };
            assert_eq!((&ours.class_id, &ours.items), (&ps.class_id, &ps.items), "{input} → {output}");
        }
        // An unknown colour space keeps the entry as Reference wrote it.
        let odd = Descriptor::from_bytes(&from_hex(&format!("{HEAD}{}{MID}{}", "00000000434d594b", model("rgb"))).unwrap()).unwrap();
        assert_eq!(filter_from_item(&reference_item(odd)).command, UNSUPPORTED_FILTER);
    }

    /// Invert on a smart object: Reference stores no `Fltr`, but `hasoptions` and its filter id.
    #[test]
    fn invert_smart_filter_reads_and_writes_like_reference() {
        let item = Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Invert")))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "normal"))))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgbc(255.0))
            .with("BckC", rgbc(0.0))
            .with("filterID", Value::Integer(code(b"Invr")));
        let f = filter_from_item(&item);
        assert_eq!((f.command.as_str(), &f.params), ("image.adjustments.invert", &json!({})));
        let back = item_for_filter(&f).unwrap();
        assert_eq!(back.get("Fltr"), None);
        assert_eq!(back.get("hasoptions"), Some(&Value::Boolean(true)));
        assert_eq!(back.get("filterID"), Some(&Value::Integer(code(b"Invr"))));
        assert_eq!(back.get("Nm  "), Some(&Value::Text(UnicodeString::new_nul("Invert"))));
    }

    /// A `filterFXList` item as Reference writes it, around filter `fltr`.
    fn ps_item(name: &str, fltr: Descriptor, filter_id: i32) -> Descriptor {
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul(name)))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "normal"))))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgbc(0.0))
            .with("BckC", rgbc(255.0))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(filter_id))
    }

    /// Smart Sharpen's `Fltr` in the measured shape (no `presetKind`, no `Angl`).
    fn smart_sharpen(amount: f64, radius: f64, noise: f64, blur: &str) -> Descriptor {
        Descriptor::new("smartSharpen")
            .with("useLegacy", Value::Boolean(false))
            .with("Amnt", unit(b"#Prc", amount))
            .with("Rds ", unit(b"#Pxl", radius))
            .with("noiseReduction", unit(b"#Prc", noise))
            .with("blur", enumv("blurType", blur))
    }

    fn dust(radius: i32, threshold: i32) -> Descriptor {
        Descriptor::new("DstS").with("Rds ", Value::Integer(radius)).with("Thsh", Value::Integer(threshold))
    }

    /// The `Fltr` descriptor PhotoSplice writes for `f`, after a byte round trip.
    fn written_fltr(f: &SmartFilter) -> Descriptor {
        let d = Descriptor::from_bytes(&item_for_filter(f).unwrap().to_bytes()).unwrap();
        get_desc(&d, "Fltr").unwrap().clone()
    }

    /// Measured in Reference: Smart Sharpen 120 %, 2.5 px, noise 5 %, Gaussian Blur
    /// (filterID 1131); the default entry adds `presetKind` first, which is not kept.
    #[test]
    fn smart_sharpen_reference_entry_opens_and_writes_back() {
        let fltr = smart_sharpen(120.0, 2.5, 5.0, "GsnB");
        let item = ps_item("Smart Sharpen...", fltr.clone(), 1131);
        let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
        assert_eq!(f.command, "filter.sharpen.smartSharpen");
        assert_eq!(f.params, json!({"amount": 120.0, "radius": 2.5, "reduceNoise": 5.0}));
        assert_eq!(written_fltr(&f), fltr);
        let d = item_for_filter(&f).unwrap();
        assert_eq!(int(&d, "filterID"), Some(1131));
        assert_eq!(get_desc(&d, "Fltr").unwrap().class_id, Id::Str(b"smartSharpen".to_vec()));
        // The four-character keys and enum values are codes, as Reference writes them.
        let bytes = d.to_bytes();
        assert_eq!(count(&bytes, b"\0\0\0\0blurenum\0\0\0\x08blurType\0\0\0\0GsnB"), 1);
        assert_eq!(count(&bytes, b"\0\0\0\0Rds UntF#Pxl"), 1);

        // With `presetKind` (any value): opens, but the params hold only the engine's own keys
        // (it rejects unknown ones), and a re-save leaves it out as Reference does for explicit
        // values.
        for kind in ["presetKindDefault", "presetKindCustom", "Xxxx"] {
            let mut with_preset = Descriptor::new("smartSharpen").with("presetKind", enumv("presetKindType", kind));
            with_preset.items.extend(smart_sharpen(200.0, 1.0, 10.0, "GsnB").items);
            let f = filter_from_item(&Descriptor::from_bytes(&ps_item("Smart Sharpen...", with_preset, 1131).to_bytes()).unwrap());
            assert_eq!(f.command, "filter.sharpen.smartSharpen");
            let keys: Vec<&str> = f.params.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(keys.len(), 3, "{keys:?}");
            assert!(keys.iter().all(|k| ["amount", "radius", "reduceNoise"].contains(k)), "{keys:?}");
            assert_eq!(f.params, json!({"amount": 200.0, "radius": 1.0, "reduceNoise": 10.0}));
            assert_eq!(written_fltr(&f), smart_sharpen(200.0, 1.0, 10.0, "GsnB"));
        }

        // Without options PhotoSplice writes the engine's defaults, Gaussian Blur.
        assert_eq!(written_fltr(&sf("filter.sharpen.smartSharpen", json!({}))), smart_sharpen(100.0, 1.0, 10.0, "GsnB"));
    }

    /// Lens Blur (Reference's default), Motion Blur and legacy mode render differently from
    /// our Smart Sharpen, so those entries stay verbatim.
    #[test]
    fn smart_sharpen_settings_we_dont_render_stay_verbatim() {
        let mut default_entry = Descriptor::new("smartSharpen").with("presetKind", enumv("presetKindType", "presetKindDefault"));
        default_entry.items.extend(smart_sharpen(200.0, 1.0, 10.0, "lensBlur").items);
        let motion = smart_sharpen(80.0, 1.5, 0.0, "MtnB").with("Angl", Value::Integer(30));
        let mut legacy = smart_sharpen(100.0, 1.0, 10.0, "GsnB");
        set(&mut legacy, "useLegacy", Value::Boolean(true));
        for fltr in [default_entry, motion, legacy] {
            let item = ps_item("Smart Sharpen...", fltr, 1131);
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER);
            assert_eq!(f.params["filterID"], 1131);
            assert_eq!(item_for_filter(&f).unwrap(), item);
        }
    }

    #[test]
    fn malformed_smart_sharpen_is_kept_verbatim() {
        let g = || smart_sharpen(100.0, 1.0, 10.0, "GsnB");
        let without = |key: &str| {
            let mut d = g();
            d.items.retain(|(k, _)| !k.is(key));
            d
        };
        let with = |key: &str, v: Value| {
            let mut d = g();
            set(&mut d, key, v);
            d
        };
        let cases = vec![
            without("useLegacy"),
            without("Amnt"),
            without("Rds "),
            without("noiseReduction"),
            without("blur"),
            with("Amnt", Value::Double(100.0)),
            with("Amnt", unit(b"#Pxl", 100.0)),
            with("Rds ", Value::Integer(1)),
            with("useLegacy", Value::Integer(0)),
            with("Amnt", unit(b"#Prc", 0.0)),
            with("Amnt", unit(b"#Prc", 501.0)),
            with("Rds ", unit(b"#Pxl", 0.05)),
            with("Rds ", unit(b"#Pxl", 65.0)),
            with("Rds ", unit(b"#Pxl", f64::NAN)),
            with("noiseReduction", unit(b"#Prc", -1.0)),
            with("noiseReduction", unit(b"#Prc", f64::INFINITY)),
            with("blur", enumv("blurType", "Xxxx")),
            with("blur", enumv("BlrM", "GsnB")),
            with("blur", Value::Integer(0)),
            with("presetKind", Value::Integer(1)),
            g().with("Angl", Value::Integer(30)),
            g().with("shadowMode", Value::Descriptor(Descriptor::new("adaptCorrectTones"))),
        ];
        for fltr in cases {
            let item = ps_item("Smart Sharpen...", fltr, 1131);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{:?}", get_desc(&item, "Fltr"));
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes());
        }
        // No `Fltr` at all (hasoptions false).
        let bare = Descriptor::new("filterFX").with("filterID", Value::Integer(1131));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
    }

    /// Measured in Reference: Dust & Scratches at its defaults (1, 0) and at 4, 20 (filterID
    /// `DstS`, 1148417107; both settings `long`).
    #[test]
    fn dust_and_scratches_reference_entry_opens_and_writes_back() {
        for (radius, threshold) in [(1, 0), (4, 20), (500, 255)] {
            let fltr = dust(radius, threshold);
            let item = ps_item("Dust & Scratches...", fltr.clone(), 1_148_417_107);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!(f.command, "filter.noise.dustAndScratches");
            assert_eq!(f.params, json!({"radius": radius, "threshold": threshold}));
            assert_eq!(written_fltr(&f), fltr);
            assert_eq!(int(&item_for_filter(&f).unwrap(), "filterID"), Some(1_148_417_107));
        }
        // No `Fltr` (hasoptions false): kept verbatim.
        let bare = Descriptor::new("filterFX").with("filterID", Value::Integer(code(b"DstS")));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
    }

    #[test]
    fn malformed_dust_and_scratches_is_kept_verbatim() {
        let cases = vec![
            Descriptor::new("DstS").with("Thsh", Value::Integer(0)),
            Descriptor::new("DstS").with("Rds ", Value::Integer(1)),
            Descriptor::new("DstS").with("Rds ", Value::Double(1.0)).with("Thsh", Value::Integer(0)),
            Descriptor::new("DstS").with("Rds ", unit(b"#Pxl", 1.0)).with("Thsh", Value::Integer(0)),
            Descriptor::new("DstS").with("Rds ", Value::Integer(1)).with("Thsh", Value::Boolean(false)),
            dust(0, 0),
            dust(501, 0),
            dust(1, -1),
            dust(1, 256),
            dust(i32::MIN, i32::MAX),
            dust(1, 0).with("Xtra", Value::Integer(1)),
        ];
        for fltr in cases {
            let item = ps_item("Dust & Scratches...", fltr, code(b"DstS"));
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{:?}", get_desc(&item, "Fltr"));
            assert_eq!(item_for_filter(&f).unwrap(), item);
        }
    }

    /// Every option's range ends round trip; hostile params are written in range (the engine
    /// clamps the same way), never a panic.
    #[test]
    fn smart_sharpen_and_dust_option_values_round_trip() {
        let mut cases = Vec::new();
        for amount in [1.0, 100.0, 500.0] {
            for radius in [0.1, 1.0, 64.0] {
                for noise in [0.0, 10.0, 100.0] {
                    cases.push(sf("filter.sharpen.smartSharpen", json!({"amount": amount, "radius": radius, "reduceNoise": noise})));
                }
            }
        }
        for radius in [1, 2, 100, 500] {
            for threshold in [0, 1, 128, 255] {
                cases.push(sf("filter.noise.dustAndScratches", json!({"radius": radius, "threshold": threshold})));
            }
        }
        for f in cases {
            let back = filter_from_item(&Descriptor::from_bytes(&item_for_filter(&f).unwrap().to_bytes()).unwrap());
            assert_eq!(back, f);
        }
        let defaults = json!({"amount": 100.0, "radius": 1.0, "reduceNoise": 10.0});
        for (command, p, want) in [
            (
                "filter.sharpen.smartSharpen",
                json!({"amount": 1e9, "radius": -5.0, "reduceNoise": "x"}),
                json!({"amount": 500.0, "radius": 0.1, "reduceNoise": 10.0}),
            ),
            ("filter.sharpen.smartSharpen", json!({"presetKind": "presetKindDefault", "amount": null}), defaults.clone()),
            ("filter.sharpen.smartSharpen", json!(null), defaults.clone()),
            ("filter.noise.dustAndScratches", json!({"radius": 2.4, "threshold": 1e12}), json!({"radius": 2, "threshold": 255})),
            ("filter.noise.dustAndScratches", json!({"radius": -3, "threshold": -3}), json!({"radius": 1, "threshold": 0})),
            ("filter.noise.dustAndScratches", json!([]), json!({"radius": 1, "threshold": 0})),
        ] {
            let back = filter_from_item(&item_for_filter(&sf(command, p.clone())).unwrap());
            assert_eq!((back.command.as_str(), &back.params), (command, &want), "{p}");
        }
    }

    /// A `filterFX` entry shaped as Reference saves it (measured in Reference: the filter applied
    /// through Action Manager to a smart object, the PSD saved, `filterFX` read back).
    fn stylize_item(filter_id: &[u8; 4], fltr: Descriptor) -> Descriptor {
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Filter...")))
            .with("blendOptions", blend_options(&sf("", J::Null)))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgbc(0.0))
            .with("BckC", rgbc(255.0))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(code(filter_id)))
    }

    #[test]
    fn stylize_and_pixelate_filters_open_from_reference_shapes() {
        let cases = [
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "Nrml")), "filter.stylize.diffuse", json!({"mode": "normal"})),
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "DrkO")), "filter.stylize.diffuse", json!({"mode": "darkenOnly"})),
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "LghO")), "filter.stylize.diffuse", json!({"mode": "lightenOnly"})),
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "anisotropic")), "filter.stylize.diffuse", json!({"mode": "anisotropic"})),
            (
                b"TrcC",
                Descriptor::new("TrcC").with("Lvl ", Value::Integer(128)).with("Edg ", enumv("CntE", "Upr ")),
                "filter.stylize.traceContour",
                json!({"level": 128, "edge": "upper"}),
            ),
            (
                b"TrcC",
                Descriptor::new("TrcC").with("Lvl ", Value::Integer(60)).with("Edg ", enumv("CntE", "Lwr ")),
                "filter.stylize.traceContour",
                json!({"level": 60, "edge": "lower"}),
            ),
            (b"Crst", Descriptor::new("Crst").with("ClSz", Value::Integer(10)), "filter.pixelate.crystallize", json!({"cellSize": 10})),
            (
                b"Pntl",
                Descriptor::new("Pntl").with("ClSz", Value::Integer(7)),
                "filter.pixelate.pointillize",
                json!({"cellSize": 7, "background": [1.0, 1.0, 1.0, 1.0]}),
            ),
        ];
        for (id, fltr, command, params) in cases {
            let item = stylize_item(id, fltr);
            // Through bytes, as read from a file.
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!((f.command.as_str(), &f.params), (command, &params));
            // Written back in the measured shape: same class, keys, value types and filterID.
            let back = item_for_filter(&f).unwrap();
            for key in ["Fltr", "filterID", "BckC"] {
                assert_eq!(back.get(key), item.get(key), "{command} {key}");
            }
        }
        // The `anisotropic` mode is a long id, as Reference writes it.
        let d = item_for_filter(&sf("filter.stylize.diffuse", json!({"mode": "anisotropic"}))).unwrap();
        let Some(Value::Descriptor(fltr)) = d.get("Fltr") else { panic!("no Fltr") };
        assert!(matches!(fltr.get("Md  "), Some(Value::Enumerated { value: Id::Str(v), .. }) if v == b"anisotropic"));
        // Pointillize takes the entry's background colour; the others ignore it.
        let mut item = stylize_item(b"Pntl", Descriptor::new("Pntl").with("ClSz", Value::Integer(7)));
        set(&mut item, "BckC", rgbc(51.0));
        let f = filter_from_item(&item);
        assert_eq!(f.params["background"], json!([0.2, 0.2, 0.2, 1.0]));
        assert_eq!(item_for_filter(&f).unwrap().get("BckC"), Some(&rgbc(51.0)));
        let mut item = stylize_item(b"Crst", Descriptor::new("Crst").with("ClSz", Value::Integer(7)));
        set(&mut item, "BckC", rgbc(51.0));
        assert_eq!(filter_from_item(&item).params, json!({"cellSize": 7}));
        // Our random seed has no PSD key: it is not written.
        let fltr = |c: &str, p: J| item_for_filter(&sf(c, p)).unwrap().get("Fltr").cloned();
        assert_eq!(
            fltr("filter.stylize.diffuse", json!({"mode": "normal", "seed": 7})),
            Some(Value::Descriptor(Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "Nrml"))))
        );
        // Defaults and out-of-range values are written in Reference's ranges.
        assert_eq!(
            fltr("filter.stylize.traceContour", json!({})),
            Some(Value::Descriptor(Descriptor::new("TrcC").with("Lvl ", Value::Integer(128)).with("Edg ", enumv("CntE", "Lwr "))))
        );
        assert_eq!(fltr("filter.pixelate.crystallize", json!({})), Some(Value::Descriptor(Descriptor::new("Crst").with("ClSz", Value::Integer(10)))));
        assert_eq!(fltr("filter.pixelate.pointillize", json!({})), Some(Value::Descriptor(Descriptor::new("Pntl").with("ClSz", Value::Integer(5)))));
        assert_eq!(
            fltr("filter.pixelate.crystallize", json!({"cellSize": 1e9})),
            Some(Value::Descriptor(Descriptor::new("Crst").with("ClSz", Value::Integer(300))))
        );
        assert_eq!(
            fltr("filter.pixelate.pointillize", json!({"cellSize": "big"})),
            Some(Value::Descriptor(Descriptor::new("Pntl").with("ClSz", Value::Integer(5))))
        );
        assert_eq!(
            fltr("filter.stylize.traceContour", json!({"level": -40, "edge": "upper"})),
            Some(Value::Descriptor(Descriptor::new("TrcC").with("Lvl ", Value::Integer(0)).with("Edg ", enumv("CntE", "Upr "))))
        );
    }

    #[test]
    fn malformed_stylize_and_pixelate_filters_are_kept_verbatim() {
        let long = Value::Integer;
        let cases = [
            // Missing keys.
            (b"Dfs ", Descriptor::new("Dfs ")),
            (b"TrcC", Descriptor::new("TrcC").with("Lvl ", long(60))),
            (b"TrcC", Descriptor::new("TrcC").with("Edg ", enumv("CntE", "Upr "))),
            (b"Crst", Descriptor::new("Crst")),
            (b"Pntl", Descriptor::new("Pntl")),
            // Unknown enum values or enum types.
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("DfsM", "Wild"))),
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", enumv("BlnM", "Nrml"))),
            (b"TrcC", Descriptor::new("TrcC").with("Lvl ", long(60)).with("Edg ", enumv("CntE", "Mddl"))),
            // Wrong types (also NaN).
            (b"Dfs ", Descriptor::new("Dfs ").with("Md  ", long(1))),
            (b"TrcC", Descriptor::new("TrcC").with("Lvl ", Value::Double(60.0)).with("Edg ", enumv("CntE", "Upr "))),
            (b"Crst", Descriptor::new("Crst").with("ClSz", unit(b"#Pxl", 10.0))),
            (b"Pntl", Descriptor::new("Pntl").with("ClSz", Value::Double(f64::NAN))),
            // Out of range.
            (b"TrcC", Descriptor::new("TrcC").with("Lvl ", long(256)).with("Edg ", enumv("CntE", "Upr "))),
            (b"TrcC", Descriptor::new("TrcC").with("Lvl ", long(-1)).with("Edg ", enumv("CntE", "Upr "))),
            (b"Crst", Descriptor::new("Crst").with("ClSz", long(2))),
            (b"Pntl", Descriptor::new("Pntl").with("ClSz", long(i32::MAX))),
        ];
        for (id, fltr) in cases {
            let item = stylize_item(id, fltr);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{item:?}");
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes());
        }
        // Saved without options (`hasoptions` false, no `Fltr`): kept verbatim.
        let bare = Descriptor::new("filterFX").with("hasoptions", Value::Boolean(false)).with("filterID", Value::Integer(code(b"Crst")));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
        // A Pointillize entry whose background colour is unreadable is kept verbatim too.
        for bad in [Value::Integer(3), Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(0.0)))] {
            let mut item = stylize_item(b"Pntl", Descriptor::new("Pntl").with("ClSz", Value::Integer(7)));
            set(&mut item, "BckC", bad);
            assert_eq!(filter_from_item(&item).command, UNSUPPORTED_FILTER);
        }
        // Values with no PSD equivalent are reported, not guessed.
        for (c, p) in [
            ("filter.stylize.diffuse", json!({"mode": "sideways"})),
            ("filter.stylize.diffuse", json!({"mode": 3})),
            ("filter.stylize.traceContour", json!({"edge": "middle"})),
            ("filter.pixelate.pointillize", json!({"background": "teal"})),
            ("filter.pixelate.pointillize", json!({"background": [1.0]})),
        ] {
            assert!(item_for_filter(&sf(c, p.clone())).is_err(), "{c} {p}");
        }
    }

    /// Every option value of Wind, Extrude and Tiles (and the ends of their ranges).
    fn wind_extrude_tiles_settings() -> Vec<SmartFilter> {
        let mut v = Vec::new();
        for method in ["wind", "blast", "stagger"] {
            for direction in ["fromRight", "fromLeft"] {
                v.push(sf("filter.stylize.wind", json!({"method": method, "direction": direction})));
            }
        }
        for t in ["blocks", "pyramids"] {
            for mode in ["random", "levelBased"] {
                for (solid, mask) in [(false, false), (true, false), (false, true), (true, true)] {
                    v.push(sf(
                        "filter.stylize.extrude",
                        json!({"type": t, "size": 7, "depth": 9, "depthMode": mode, "solidFrontFaces": solid, "maskIncompleteBlocks": mask}),
                    ));
                }
            }
        }
        v.push(sf(
            "filter.stylize.extrude",
            json!({"type": "blocks", "size": 2, "depth": 1, "depthMode": "random", "solidFrontFaces": false, "maskIncompleteBlocks": false}),
        ));
        v.push(sf(
            "filter.stylize.extrude",
            json!({"type": "pyramids", "size": 255, "depth": 255, "depthMode": "levelBased", "solidFrontFaces": true, "maskIncompleteBlocks": true}),
        ));
        for fill in ["background", "foreground", "inverse", "unaltered"] {
            v.push(sf(
                "filter.stylize.tiles",
                json!({"count": 6, "maxOffset": 20, "fill": fill, "foreground": [1.0, 0.0, 0.5, 1.0], "background": [0.0, 0.5, 1.0, 1.0]}),
            ));
        }
        for (count, offset) in [(1, 1), (99, 99)] {
            v.push(sf(
                "filter.stylize.tiles",
                json!({"count": count, "maxOffset": offset, "fill": "background", "foreground": [0.0, 0.0, 0.0, 1.0], "background": [1.0, 1.0, 1.0, 1.0]}),
            ));
        }
        v
    }

    /// A `filterFX` entry shaped as Reference saves Wind, Extrude and Tiles (measured in Reference:
    /// applied through Action Manager to a smart object, saved, `filterFX` read back): the item's
    /// `FrgC`/`BckC` are the document colours, `Fltr` holds the settings, `filterID` the class code.
    fn measured_item(fltr: Descriptor, fg: f64, bg: f64) -> Descriptor {
        let id = code(fltr.class_id.as_bytes().try_into().unwrap());
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Filter...")))
            .with("blendOptions", blend_options(&sf("", J::Null)))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgbc(fg))
            .with("BckC", rgbc(bg))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(id))
    }

    fn wind(method: &str, direction: &str) -> Descriptor {
        Descriptor::new("Wnd ").with("WndM", enumv("WndM", method)).with("Drct", enumv("Drct", direction))
    }

    fn extrude(t: &str, size: Value, depth: Value, mode: &str, solid: Value, mask: Value) -> Descriptor {
        Descriptor::new("Extr")
            .with("ExtT", enumv("ExtT", t))
            .with("ExtS", size)
            .with("ExtD", depth)
            .with("ExtR", enumv("ExtR", mode))
            .with("ExtF", solid)
            .with("ExtM", mask)
    }

    fn tiles(count: Value, offset: Value, fill: &str) -> Descriptor {
        Descriptor::new("Tls ").with("TlNm", count).with("TlOf", offset).with("FlCl", enumv("FlCl", fill))
    }

    #[test]
    fn wind_extrude_tiles_open_from_reference_shapes() {
        let (long, yes, no) = (Value::Integer, Value::Boolean(true), Value::Boolean(false));
        let cases = [
            // The measured files.
            (wind("Blst", "Left"), "filter.stylize.wind", json!({"method": "blast", "direction": "fromRight"})),
            (wind("Stgr", "Rght"), "filter.stylize.wind", json!({"method": "stagger", "direction": "fromLeft"})),
            (wind("Wnd ", "Rght"), "filter.stylize.wind", json!({"method": "wind", "direction": "fromLeft"})),
            (
                extrude("Blks", long(7), long(9), "Rndm", yes.clone(), no.clone()),
                "filter.stylize.extrude",
                json!({"type": "blocks", "size": 7, "depth": 9, "depthMode": "random", "solidFrontFaces": true, "maskIncompleteBlocks": false}),
            ),
            (
                extrude("Pyrm", long(12), long(20), "LvlB", no, yes),
                "filter.stylize.extrude",
                json!({"type": "pyramids", "size": 12, "depth": 20, "depthMode": "levelBased", "solidFrontFaces": false, "maskIncompleteBlocks": true}),
            ),
            (
                tiles(long(6), long(20), "FlFr"),
                "filter.stylize.tiles",
                json!({"count": 6, "maxOffset": 20, "fill": "foreground", "foreground": [0.2, 0.2, 0.2, 1.0], "background": [1.0, 1.0, 1.0, 1.0]}),
            ),
            (
                tiles(long(4), long(5), "FlIn"),
                "filter.stylize.tiles",
                json!({"count": 4, "maxOffset": 5, "fill": "inverse", "foreground": [0.2, 0.2, 0.2, 1.0], "background": [1.0, 1.0, 1.0, 1.0]}),
            ),
            (
                tiles(long(10), long(10), "FlBc"),
                "filter.stylize.tiles",
                json!({"count": 10, "maxOffset": 10, "fill": "background", "foreground": [0.2, 0.2, 0.2, 1.0], "background": [1.0, 1.0, 1.0, 1.0]}),
            ),
            (
                tiles(long(99), long(1), "FlSm"),
                "filter.stylize.tiles",
                json!({"count": 99, "maxOffset": 1, "fill": "unaltered", "foreground": [0.2, 0.2, 0.2, 1.0], "background": [1.0, 1.0, 1.0, 1.0]}),
            ),
        ];
        for (fltr, command, params) in cases {
            let item = measured_item(fltr, 51.0, 255.0);
            // Through bytes, as read from a file.
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!((f.command.as_str(), &f.params), (command, &params));
            // Written back in the measured shape: same class, keys and their order, value types
            // (long, bool, enum with its type), filterID; Tiles also its colours.
            let back = item_for_filter(&f).unwrap();
            assert_eq!(get_desc(&back, "Fltr").map(Descriptor::to_bytes), get_desc(&item, "Fltr").map(Descriptor::to_bytes), "{command}");
            assert_eq!(back.get("filterID"), item.get("filterID"), "{command}");
            if command == "filter.stylize.tiles" {
                assert_eq!((back.get("FrgC"), back.get("BckC")), (item.get("FrgC"), item.get("BckC")));
            }
        }
        // The class codes: numeric filterIDs of the four-char classes.
        for (c, id) in [("filter.stylize.wind", 1466852384), ("filter.stylize.extrude", 1165522034), ("filter.stylize.tiles", 1416393504)] {
            assert_eq!(item_for_filter(&sf(c, json!({}))).unwrap().get("filterID"), Some(&Value::Integer(id)));
        }
        // A filter found by its filterID alone (no `Fltr` class to go by) still needs its settings.
        let bare = Descriptor::new("filterFX").with("hasoptions", Value::Boolean(false)).with("filterID", Value::Integer(1466852384));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
        // Only Tiles reads the entry's colours; Wind and Extrude write the defaults.
        let f = filter_from_item(&measured_item(wind("Wnd ", "Left"), 51.0, 0.0));
        assert_eq!(f.params, json!({"method": "wind", "direction": "fromRight"}));
        let back = item_for_filter(&f).unwrap();
        assert_eq!((back.get("FrgC"), back.get("BckC")), (Some(&rgbc(0.0)), Some(&rgbc(255.0))));
        // Tiles without colours in its params (or the entry) writes the engine's black and white.
        let f = filter_from_item(&Descriptor::new("filterFX").with("Fltr", Value::Descriptor(tiles(long(4), long(5), "FlBc"))));
        assert_eq!(f.params, json!({"count": 4, "maxOffset": 5, "fill": "background"}));
        let back = item_for_filter(&f).unwrap();
        assert_eq!((back.get("FrgC"), back.get("BckC")), (Some(&rgbc(0.0)), Some(&rgbc(255.0))));
    }

    #[test]
    fn wind_extrude_tiles_write_defaults_and_reference_ranges() {
        let fltr = |c: &str, p: J| match item_for_filter(&sf(c, p)).unwrap().get("Fltr") {
            Some(Value::Descriptor(d)) => d.clone(),
            other => panic!("no Fltr: {other:?}"),
        };
        let long = Value::Integer;
        let (yes, no) = (Value::Boolean(true), Value::Boolean(false));
        // Defaults are the engine's; our random seed has no PSD key and is not written.
        assert_eq!(fltr("filter.stylize.wind", json!({"seed": 9})), wind("Wnd ", "Left"));
        assert_eq!(fltr("filter.stylize.extrude", json!({"seed": 9})), extrude("Blks", long(30), long(30), "Rndm", no.clone(), no.clone()));
        assert_eq!(fltr("filter.stylize.tiles", json!({"seed": 9})), tiles(long(10), long(10), "FlBc"));
        // Out of range, fractional, non-numeric and non-bool values as the engine reads them.
        assert_eq!(
            fltr("filter.stylize.extrude", json!({"size": 1e12, "depth": -5, "solidFrontFaces": "yes", "maskIncompleteBlocks": true})),
            extrude("Blks", long(255), long(1), "Rndm", no.clone(), yes)
        );
        assert_eq!(fltr("filter.stylize.tiles", json!({"count": 0, "maxOffset": 12.6})), tiles(long(1), long(13), "FlBc"));
        assert_eq!(fltr("filter.stylize.tiles", json!({"count": "many", "maxOffset": 1000})), tiles(long(10), long(99), "FlBc"));
        assert_eq!(fltr("filter.stylize.extrude", json!({"size": f64::NAN})), extrude("Blks", long(30), long(30), "Rndm", no.clone(), no));
    }

    #[test]
    fn malformed_wind_extrude_tiles_are_kept_verbatim() {
        let long = Value::Integer;
        let (yes, no) = (Value::Boolean(true), Value::Boolean(false));
        let cases = [
            // Missing keys.
            Descriptor::new("Wnd "),
            Descriptor::new("Wnd ").with("WndM", enumv("WndM", "Blst")),
            Descriptor::new("Wnd ").with("Drct", enumv("Drct", "Left")),
            Descriptor::new("Extr").with("ExtT", enumv("ExtT", "Blks")).with("ExtS", long(7)).with("ExtD", long(9)).with("ExtR", enumv("ExtR", "Rndm")),
            Descriptor::new("Tls ").with("TlNm", long(6)).with("TlOf", long(20)),
            Descriptor::new("Tls ").with("TlNm", long(6)).with("FlCl", enumv("FlCl", "FlFr")),
            // Unknown enum values and enum types (Reference falls back to a default for these;
            // we keep them as they are rather than guess).
            wind("Wild", "Left"),
            wind("Blst", "Up  "),
            Descriptor::new("Wnd ").with("WndM", enumv("Drct", "Blst")).with("Drct", enumv("Drct", "Left")),
            extrude("Cube", long(7), long(9), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(7), long(9), "Sine", yes.clone(), no.clone()),
            tiles(long(6), long(20), "FlXx"),
            Descriptor::new("Tls ").with("TlNm", long(6)).with("TlOf", long(20)).with("FlCl", enumv("BlnM", "FlFr")),
            // Wrong types (also NaN).
            Descriptor::new("Wnd ").with("WndM", long(1)).with("Drct", enumv("Drct", "Left")),
            extrude("Blks", Value::Double(7.0), long(9), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(7), unit(b"#Pxl", 9.0), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(7), long(9), "Rndm", long(1), no.clone()),
            extrude("Blks", long(7), long(9), "Rndm", yes.clone(), Value::Double(f64::NAN)),
            tiles(Value::Double(f64::NAN), long(20), "FlFr"),
            tiles(long(6), Value::Text(UnicodeString::new_nul("20")), "FlFr"),
            // Out of range.
            extrude("Blks", long(1), long(9), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(256), long(9), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(7), long(0), "Rndm", yes.clone(), no.clone()),
            extrude("Blks", long(7), long(i32::MAX), "Rndm", yes, no),
            tiles(long(0), long(20), "FlFr"),
            tiles(long(100), long(20), "FlFr"),
            tiles(long(6), long(0), "FlFr"),
            tiles(long(6), long(i32::MIN), "FlFr"),
        ];
        for fltr in cases {
            let item = measured_item(fltr, 0.0, 255.0);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{item:?}");
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes());
        }
        // A Tiles entry whose colour is unreadable is kept verbatim too.
        for (key, bad) in [
            ("FrgC", Value::Integer(3)),
            ("BckC", Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(0.0)))),
            (
                "BckC",
                Value::Descriptor(
                    Descriptor::new("RGBC").with("Rd  ", Value::Double(f64::NAN)).with("Grn ", Value::Double(0.0)).with("Bl  ", Value::Double(0.0)),
                ),
            ),
        ] {
            let mut item = measured_item(tiles(long(6), long(20), "FlFr"), 0.0, 255.0);
            set(&mut item, key, bad);
            assert_eq!(filter_from_item(&item).command, UNSUPPORTED_FILTER);
        }
        // Values with no PSD equivalent are reported, not guessed.
        for (c, p) in [
            ("filter.stylize.wind", json!({"method": "gale"})),
            ("filter.stylize.wind", json!({"direction": "fromTop"})),
            ("filter.stylize.wind", json!({"direction": 1})),
            ("filter.stylize.extrude", json!({"type": "cubes"})),
            ("filter.stylize.extrude", json!({"depthMode": null})),
            ("filter.stylize.tiles", json!({"fill": "transparent"})),
            ("filter.stylize.tiles", json!({"foreground": "teal"})),
            ("filter.stylize.tiles", json!({"background": [1.0]})),
            ("filter.stylize.tiles", json!({"background": [f64::NAN, 0.0, 0.0]})),
        ] {
            assert!(item_for_filter(&sf(c, p.clone())).is_err(), "{c} {p}");
        }
    }

    fn surface_blur(rds: f64, thsh: i32) -> Descriptor {
        Descriptor::new("surfaceBlur").with("Rds ", unit(b"#Pxl", rds)).with("Thsh", Value::Integer(thsh))
    }

    fn smart_blur(rds: f64, thsh: f64, q: &str, m: &str) -> Descriptor {
        Descriptor::new("SmrB").with("Rds ", Value::Double(rds)).with("Thsh", Value::Double(thsh)).with("SmBQ", enumv("SmBQ", q)).with("SmBM", enumv("SmBM", m))
    }

    fn radial_blur(amnt: i32, m: &str, q: &str) -> Descriptor {
        Descriptor::new("RdlB").with("Amnt", Value::Integer(amnt)).with("BlrM", enumv("BlrM", m)).with("BlrQ", enumv("BlrQ", q))
    }

    /// The `Fltr` shapes measured in Reference (each filter applied to a smart object through
    /// Action Manager, saved, and `filterFX` read back) open as our filters and are written back
    /// with the same keys, value types, units, enums and filter ids.
    #[test]
    fn blur_family_matches_reference_shapes() {
        let smart = code(b"SmrB");
        let radial = code(b"RdlB");
        assert_eq!((smart, radial), (1_399_681_602, 1_382_313_026));
        let cases = [
            (surface_blur(5.0, 15), 1135, "filter.blur.surfaceBlur", json!({"radius": 5.0, "threshold": 15})),
            (surface_blur(12.0, 40), 1135, "filter.blur.surfaceBlur", json!({"radius": 12.0, "threshold": 40})),
            (
                smart_blur(5.0, 25.0, "SBQH", "SBMN"),
                smart,
                "filter.blur.smartBlur",
                json!({"radius": 5.0, "threshold": 25.0, "quality": "high", "mode": "normal"}),
            ),
            (
                smart_blur(3.0, 30.0, "SBQL", "SBME"),
                smart,
                "filter.blur.smartBlur",
                json!({"radius": 3.0, "threshold": 30.0, "quality": "low", "mode": "edgeOnly"}),
            ),
            (
                smart_blur(3.0, 30.0, "SBQM", "SBMO"),
                smart,
                "filter.blur.smartBlur",
                json!({"radius": 3.0, "threshold": 30.0, "quality": "medium", "mode": "overlayEdge"}),
            ),
            (radial_blur(10, "Spn ", "Drft"), radial, "filter.blur.radialBlur", json!({"amount": 10, "method": "spin", "quality": "draft"})),
            (radial_blur(20, "Spn ", "Bst "), radial, "filter.blur.radialBlur", json!({"amount": 20, "method": "spin", "quality": "best"})),
            (radial_blur(20, "Zm  ", "Gd  "), radial, "filter.blur.radialBlur", json!({"amount": 20, "method": "zoom", "quality": "good"})),
        ];
        for (fltr, id, command, params) in cases {
            let item = ps_item("x", fltr.clone(), id);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!((f.command.as_str(), &f.params), (command, &params), "{fltr:?}");
            let out = item_for_filter(&f).unwrap();
            assert_eq!(out.get("filterID"), Some(&Value::Integer(id)));
            assert_eq!(out.get("hasoptions"), Some(&Value::Boolean(true)));
            // Byte-identical filter descriptor: class id, four-char keys, types, units and enums.
            let Some(Value::Descriptor(w)) = out.get("Fltr") else { panic!("no Fltr for {command}") };
            assert_eq!(w.to_bytes(), fltr.to_bytes(), "{command}");
        }
        // Surface Blur's class is a string id; Smart Blur's and Radial Blur's are four-char codes.
        assert_eq!(surface_blur(1.0, 2).class_id, Id::Str(b"surfaceBlur".to_vec()));
        assert_eq!(radial_blur(1, "Spn ", "Gd  ").class_id, Id::Code(*b"RdlB"));
        // Unset options are written with the dialog defaults.
        let fltr = |c: &str, p: J| item_for_filter(&sf(c, p)).unwrap().get("Fltr").cloned();
        assert_eq!(fltr("filter.blur.surfaceBlur", json!({})), Some(Value::Descriptor(surface_blur(5.0, 15))));
        assert_eq!(fltr("filter.blur.smartBlur", json!({})), Some(Value::Descriptor(smart_blur(3.0, 25.0, "SBQH", "SBMN"))));
        assert_eq!(fltr("filter.blur.radialBlur", json!({"centerX": 0.5, "centerY": 0.5})), Some(Value::Descriptor(radial_blur(10, "Spn ", "Gd  "))));
    }

    fn deinterlace(e: &str, c: &str) -> Descriptor {
        Descriptor::new("Dntr").with("IntE", enumv("IntE", e)).with("IntC", enumv("IntC", c))
    }

    fn lens_flare(brightness: i32, x: f64, y: f64, lens: &str) -> Descriptor {
        let centre = Descriptor::new("Pnt ").with("Hrzn", Value::Double(x)).with("Vrtc", Value::Double(y));
        Descriptor::new("LnsF").with("Brgh", Value::Integer(brightness)).with("FlrC", Value::Descriptor(centre)).with("Lns ", enumv("Lns ", lens))
    }

    fn reduce_noise(colour: f64, sharpen: f64, jpeg: bool, channels: &[(&[u8; 4], i32, i32)]) -> Descriptor {
        let list = channels
            .iter()
            .map(|(c, a, e)| {
                Value::Descriptor(
                    Descriptor::new("channelDenoiseParams").with("Chnl", channel_ref(c)).with("Amnt", Value::Integer(*a)).with("EdgF", Value::Integer(*e)),
                )
            })
            .collect();
        Descriptor::new("denoise")
            .with("ClNs", unit(b"#Prc", colour))
            .with("Shrp", unit(b"#Prc", sharpen))
            .with("removeJPEGArtifact", Value::Boolean(jpeg))
            .with("channelDenoise", Value::List(list))
    }

    fn shape_blur(radius: f64) -> Descriptor {
        Descriptor::new("shapeBlur").with("Rds ", unit(b"#Pxl", radius))
    }

    /// De-Interlace, Lens Flare, Reduce Noise, Shape Blur and NTSC Colors in the shapes Reference
    /// 28 saved (kit 95) open as our filters and are written back byte for byte.
    #[test]
    fn video_render_noise_filters_match_reference_shapes() {
        let (dntr, lnsf) = (code(b"Dntr"), code(b"LnsF"));
        assert_eq!((dntr, lnsf, code(b"NTSC")), (1_148_089_458, 1_282_306_886, 1_314_149_187));
        let cases = [
            (deinterlace("ElmO", "CrtI"), dntr, "filter.video.deInterlace", json!({"eliminate": "oddFields", "createBy": "interpolation"})),
            (deinterlace("ElmE", "CrtD"), dntr, "filter.video.deInterlace", json!({"eliminate": "evenFields", "createBy": "duplication"})),
            (
                lens_flare(120, 0.25, 0.625, "Zm  "),
                lnsf,
                "filter.render.lensFlare",
                json!({"brightness": 120, "centerX": 0.25, "centerY": 0.625, "lens": "zoom"}),
            ),
            (lens_flare(150, 0.5, 0.5, "Nkn "), lnsf, "filter.render.lensFlare", json!({"brightness": 150, "centerX": 0.5, "centerY": 0.5, "lens": "prime35"})),
            (
                lens_flare(90, 0.15625, 0.15625, "Nkn1"),
                lnsf,
                "filter.render.lensFlare",
                json!({"brightness": 90, "centerX": 0.15625, "centerY": 0.15625, "lens": "prime105"}),
            ),
            (
                lens_flare(100, 0.78125, 0.3125, "PnVs"),
                lnsf,
                "filter.render.lensFlare",
                json!({"brightness": 100, "centerX": 0.78125, "centerY": 0.3125, "lens": "moviePrime"}),
            ),
            (
                reduce_noise(45.0, 25.0, false, &[(b"Cmps", 6, 60)]),
                784,
                "filter.noise.reduceNoise",
                json!({"strength": 6, "preserveDetails": 60, "reduceColorNoise": 45.0, "sharpenDetails": 25.0, "removeJpegArtifact": false}),
            ),
            (
                reduce_noise(30.0, 40.0, true, &[(b"Cmps", 8, 30)]),
                784,
                "filter.noise.reduceNoise",
                json!({"strength": 8, "preserveDetails": 30, "reduceColorNoise": 30.0, "sharpenDetails": 40.0, "removeJpegArtifact": true}),
            ),
            (shape_blur(10.0), 880, "filter.blur.shapeBlur", json!({"radius": 10.0})),
            (shape_blur(25.0), 880, "filter.blur.shapeBlur", json!({"radius": 25.0})),
        ];
        for (fltr, id, command, params) in cases {
            let item = ps_item("x", fltr.clone(), id);
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!((f.command.as_str(), &f.params), (command, &params), "{fltr:?}");
            let out = item_for_filter(&f).unwrap();
            assert_eq!(out.get("filterID"), Some(&Value::Integer(id)));
            assert_eq!(out.get("hasoptions"), Some(&Value::Boolean(true)));
            let Some(Value::Descriptor(w)) = out.get("Fltr") else { panic!("no Fltr for {command}") };
            assert_eq!(w.to_bytes(), fltr.to_bytes(), "{command}");
        }
        // NTSC Colors has no settings: no `Fltr`, found by its filter id.
        let ntsc = Descriptor::new("filterFX").with("Nm  ", Value::Text(UnicodeString::new_nul("NTSC Colors"))).with("filterID", Value::Integer(code(b"NTSC")));
        let f = filter_from_item(&ntsc);
        assert_eq!((f.command.as_str(), &f.params), ("filter.video.ntscColors", &json!({})));
        let out = item_for_filter(&f).unwrap();
        assert_eq!((out.get("hasoptions"), out.get("Fltr")), (Some(&Value::Boolean(false)), None));
        // Unset options are written with the dialog defaults.
        let fltr = |c: &str, p: J| item_for_filter(&sf(c, p)).unwrap().get("Fltr").cloned();
        assert_eq!(fltr("filter.video.deInterlace", json!({})), Some(Value::Descriptor(deinterlace("ElmO", "CrtI"))));
        assert_eq!(fltr("filter.render.lensFlare", json!({})), Some(Value::Descriptor(lens_flare(100, 0.5, 0.5, "Zm  "))));
        assert_eq!(fltr("filter.noise.reduceNoise", json!({})), Some(Value::Descriptor(reduce_noise(45.0, 25.0, false, &[(b"Cmps", 6, 60)]))));
        assert_eq!(fltr("filter.blur.shapeBlur", json!({"shape": "circle"})), Some(Value::Descriptor(shape_blur(10.0))));
    }

    /// Entries saved without options (Reference re-runs them with its last settings), advanced
    /// per-channel Reduce Noise and malformed settings stay verbatim; a Shape Blur shape PSD can't
    /// hold is reported, never a panic.
    #[test]
    fn video_render_noise_filters_malformed_are_kept_verbatim() {
        let text = |s: &str| Value::Text(UnicodeString::new_nul(s));
        let bad = [
            (Descriptor::new("Dntr").with("IntE", enumv("IntE", "ElmO")), code(b"Dntr")),
            (deinterlace("ElmX", "CrtI"), code(b"Dntr")),
            (lens_flare(5, 0.5, 0.5, "Zm  "), code(b"LnsF")),
            (lens_flare(100, 2.0, 0.5, "Zm  "), code(b"LnsF")),
            (lens_flare(100, 0.5, 0.5, "Fish"), code(b"LnsF")),
            (Descriptor::new("LnsF").with("Brgh", Value::Integer(100)).with("FlrC", text("centre")).with("Lns ", enumv("Lns ", "Zm  ")), code(b"LnsF")),
            (reduce_noise(45.0, 25.0, false, &[(b"Cmps", 6, 60), (b"Rd  ", 2, 10)]), 784),
            (reduce_noise(45.0, 25.0, false, &[(b"Rd  ", 6, 60)]), 784),
            (reduce_noise(45.0, 25.0, false, &[(b"Cmps", 11, 60)]), 784),
            (reduce_noise(45.0, 25.0, false, &[]), 784),
            (reduce_noise(145.0, 25.0, false, &[(b"Cmps", 6, 60)]), 784),
            (shape_blur(2.0), 880),
            (shape_blur(10.0).with("Shp ", text("star")), 880),
        ];
        for (fltr, id) in bad {
            let item = ps_item("x", fltr.clone(), id);
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{fltr:?}");
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes(), "{fltr:?}");
        }
        for id in [code(b"Dntr"), code(b"LnsF")] {
            let item = Descriptor::new("filterFX").with("hasoptions", Value::Boolean(false)).with("filterID", Value::Integer(id));
            assert_eq!(filter_from_item(&item).command, UNSUPPORTED_FILTER);
        }
        let err = item_for_filter(&sf("filter.blur.shapeBlur", json!({"shape": "star"}))).unwrap_err();
        assert!(err.contains("Shape Blur"), "{err}");
        assert!(item_for_filter(&sf("filter.render.lensFlare", json!({"lens": "fisheye"}))).is_err());
        assert!(item_for_filter(&sf("filter.video.ntscColors", json!({"amount": 1}))).is_err());
    }

    /// Malformed or unmodelled blur descriptors stay verbatim (and are written back unchanged);
    /// settings PSD can't hold are reported, never a panic.
    #[test]
    fn blur_family_malformed_is_kept_verbatim() {
        let smart = code(b"SmrB");
        let radial = code(b"RdlB");
        let text = |s: &str| Value::Text(UnicodeString::new_nul(s));
        let bad = [
            // Missing keys.
            (Descriptor::new("surfaceBlur").with("Rds ", unit(b"#Pxl", 5.0)), 1135),
            (Descriptor::new("SmrB").with("Rds ", Value::Double(3.0)).with("Thsh", Value::Double(25.0)), smart),
            (Descriptor::new("RdlB").with("Amnt", Value::Integer(10)).with("BlrM", enumv("BlrM", "Spn ")), radial),
            // Wrong types.
            (Descriptor::new("surfaceBlur").with("Rds ", unit(b"#Pxl", 5.0)).with("Thsh", Value::Double(15.0)), 1135),
            (
                Descriptor::new("SmrB")
                    .with("Rds ", text("3"))
                    .with("Thsh", Value::Double(25.0))
                    .with("SmBQ", enumv("SmBQ", "SBQH"))
                    .with("SmBM", enumv("SmBM", "SBMN")),
                smart,
            ),
            (Descriptor::new("RdlB").with("Amnt", text("10")).with("BlrM", enumv("BlrM", "Spn ")).with("BlrQ", enumv("BlrQ", "Gd  ")), radial),
            (Descriptor::new("RdlB").with("Amnt", Value::Integer(10)).with("BlrM", Value::Integer(1)).with("BlrQ", enumv("BlrQ", "Gd  ")), radial),
            // Out of range, NaN and infinity.
            (surface_blur(0.5, 15), 1135),
            (surface_blur(5.0, 300), 1135),
            (surface_blur(f64::NAN, 15), 1135),
            (smart_blur(f64::INFINITY, 25.0, "SBQH", "SBMN"), smart),
            (smart_blur(3.0, 0.0, "SBQH", "SBMN"), smart),
            (radial_blur(0, "Spn ", "Gd  "), radial),
            (radial_blur(101, "Zm  ", "Gd  "), radial),
            // Unknown enum values.
            (smart_blur(3.0, 25.0, "SBQX", "SBMN"), smart),
            (smart_blur(3.0, 25.0, "Hgh ", "SBMN"), smart),
            (radial_blur(10, "Twrl", "Gd  "), radial),
            (radial_blur(10, "Spn ", "Hgh "), radial),
            // A key we don't model (an off-centre Radial Blur would carry one).
            (radial_blur(10, "Zm  ", "Gd  ").with("Cntr", Value::Descriptor(Descriptor::new("Pnt ").with("Hrzn", Value::Double(10.0)))), radial),
            (surface_blur(5.0, 15).with("Edg ", Value::Integer(1)), 1135),
        ];
        for (fltr, id) in bad {
            let item = ps_item("x", fltr.clone(), id);
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{fltr:?}");
            // Compared as bytes: a NaN setting is not equal to itself.
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes(), "{fltr:?}");
        }
        // Radial Blur at its defaults has no `Fltr` (measured): its values are not stored, so the
        // entry stays verbatim instead of guessing them.
        let no_opts = Descriptor::new("filterFX").with("hasoptions", Value::Boolean(false)).with("filterID", Value::Integer(radial));
        assert_eq!(filter_from_item(&no_opts).command, UNSUPPORTED_FILTER);
        // Settings with no PSD equivalent are errors when writing.
        for (command, p) in [
            ("filter.blur.smartBlur", json!({"quality": "ultra"})),
            ("filter.blur.smartBlur", json!({"mode": 3})),
            ("filter.blur.radialBlur", json!({"method": "twirl"})),
            ("filter.blur.radialBlur", json!({"quality": ["best"]})),
            ("filter.blur.radialBlur", json!({"centerX": 0.25})),
            ("filter.blur.radialBlur", json!({"centerY": 1.0})),
        ] {
            assert!(item_for_filter(&sf(command, p.clone())).is_err(), "{command} {p}");
        }
        // Hostile numbers write without panicking.
        for p in [json!({"radius": f64::MAX, "threshold": -1e300, "amount": 1e300}), json!({"radius": "x", "threshold": null}), json!(null), json!([1, 2])] {
            for command in ["filter.blur.surfaceBlur", "filter.blur.smartBlur", "filter.blur.radialBlur"] {
                let _ = item_for_filter(&sf(command, p.clone()));
            }
        }
    }

    #[test]
    fn unknown_filters_keep_their_descriptor() {
        let item = Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Shear...")))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "normal"))))
            .with("enab", Value::Boolean(true))
            .with("Fltr", Value::Descriptor(Descriptor::new("Shr ").with("UndA", enumv("UndA", "WrpA"))))
            .with("filterID", Value::Integer(code(b"Shr ")));
        let f = filter_from_item(&item);
        assert_eq!(f.command, UNSUPPORTED_FILTER);
        assert_eq!(f.params["name"], "Shear...");
        assert_eq!(item_for_filter(&f).unwrap(), item);
        // Hidden and re-blended: only those keys change.
        let mut g = f.clone();
        g.visible = false;
        g.blend = BlendMode::Screen;
        let back = filter_from_item(&item_for_filter(&g).unwrap());
        assert_eq!((back.visible, back.blend, &back.params), (false, BlendMode::Screen, &f.params));
        // A known filter with a setting we don't model is kept verbatim too.
        let odd = Descriptor::new("filterFX").with("Fltr", Value::Descriptor(Descriptor::new("GsnB"))).with("filterID", Value::Integer(code(b"GsnB")));
        assert_eq!(filter_from_item(&odd).command, UNSUPPORTED_FILTER);
    }

    /// A Filter Gallery item in the list form other editors write (here Chrome effects).
    fn gallery_item_with(effects: Vec<Descriptor>) -> Descriptor {
        let rgb =
            |v: f64| Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(v)).with("Grn ", Value::Double(v)).with("Bl  ", Value::Double(v)));
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Filtergalerie")))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "normal"))))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgb(0.0))
            .with("BckC", rgb(255.0))
            .with("Fltr", Value::Descriptor(Descriptor::new("GEfc").with("GEfs", Value::List(effects.into_iter().map(Value::Descriptor).collect()))))
            .with("filterID", Value::Integer(code(b"GEfc")))
    }

    fn chrome(detail: i32, smoothness: i32, visible: bool) -> Descriptor {
        Descriptor::new("GEfc")
            .with("Dtl ", Value::Integer(detail))
            .with("Smth", Value::Integer(smoothness))
            .with("GEfk", enumv("GEft", "Chrm"))
            .with("GELv", Value::Boolean(visible))
    }

    /// A `GEfs` stack maps effect by effect through the gallery table, with each effect's
    /// visibility, and is written back as a list.
    #[test]
    fn filter_gallery_stack_imports_as_editable_gallery() {
        let f = filter_from_item(&gallery_item_with(vec![chrome(12, 4, true), chrome(3, 9, false)]));
        assert_eq!(f.command, "filter.filterGallery");
        assert_eq!(
            f.params,
            json!({
                "effects": [
                    {"filter": "chrome", "params": {"detail": 12.0, "smoothness": 4.0}, "visible": true},
                    {"filter": "chrome", "params": {"detail": 3.0, "smoothness": 9.0}, "visible": false},
                ],
                "foreground": [0.0, 0.0, 0.0],
                "background": [1.0, 1.0, 1.0],
            })
        );
        // Written back and read again: unchanged, also when re-blended and hidden.
        let mut g = f.clone();
        g.blend = BlendMode::Multiply;
        g.opacity = 0.5;
        g.visible = false;
        let d = item_for_filter(&g).unwrap();
        assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), g);
        let fltr = get_desc(&d, "Fltr").unwrap();
        assert!(fltr.class_id.is("GEfc"));
        assert!(matches!(fltr.get("GEfs"), Some(Value::List(l)) if l.len() == 2));
        assert_eq!(int(&d, "filterID"), Some(code(b"GEfc")));
    }

    /// A single effect as the reference writes it: inline in `Fltr`, no `GEfs` list or `GELv`.
    fn reference_chrome(detail: i32, smoothness: i32) -> Descriptor {
        let rgb =
            |v: f64| Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(v)).with("Grn ", Value::Double(v)).with("Bl  ", Value::Double(v)));
        let fltr = Descriptor::new("GEfc").with("GEfk", enumv("GEft", "Chrm")).with("Dtl ", Value::Integer(detail)).with("Smth", Value::Integer(smoothness));
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul("Filter Gallery...")))
            .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 100.0)).with("Md  ", enumv("BlnM", "Nrml"))))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgb(255.0))
            .with("BckC", rgb(0.0))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(code(b"GEfc")))
    }

    #[test]
    fn filter_gallery_inline_effect_imports_and_writes_back_inline() {
        let item = reference_chrome(10, 4);
        let f = filter_from_item(&item);
        assert_eq!(f.command, "filter.filterGallery");
        assert_eq!(
            f.params,
            json!({
                "effects": [{"filter": "chrome", "params": {"detail": 10.0, "smoothness": 4.0}}],
                "foreground": [1.0, 1.0, 1.0],
                "background": [0.0, 0.0, 0.0],
            })
        );
        // Written back in the reference's own layout.
        let d = item_for_filter(&f).unwrap();
        assert_eq!(get_desc(&d, "Fltr").map(|f| &f.items), get_desc(&item, "Fltr").map(|f| &f.items));
        assert_eq!((get_desc(&d, "FrgC"), get_desc(&d, "BckC")), (get_desc(&item, "FrgC"), get_desc(&item, "BckC")));
        assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), f);
        // A hidden single effect needs the list (only it has a visibility flag).
        let mut hidden = f.clone();
        hidden.params["effects"][0]["visible"] = json!(false);
        let d = item_for_filter(&hidden).unwrap();
        assert!(get_desc(&d, "Fltr").unwrap().get("GEfs").is_some());
        assert_eq!(filter_from_item(&d), hidden);
        // Inline effects we don't model stay verbatim.
        let mut odd = reference_chrome(10, 4);
        set(&mut odd, "Fltr", Value::Descriptor(Descriptor::new("GEfc").with("GEfk", enumv("GEft", "Ctot")).with("Dtl ", Value::Integer(1))));
        assert_eq!(filter_from_item(&odd).command, UNSUPPORTED_FILTER);
    }

    #[test]
    fn filter_gallery_written_with_defaults_and_colours() {
        let f = sf("filter.filterGallery", json!({"effects": [{"filter": "chrome"}], "foreground": [1.0, 0.0, 0.0], "background": [0.0, 0.0, 1.0]}));
        let back = filter_from_item(&item_for_filter(&f).unwrap());
        assert_eq!(back.params["effects"][0]["params"], json!({"detail": 4.0, "smoothness": 7.0}));
        assert_eq!(back.params["foreground"], json!([1.0, 0.0, 0.0]));
        assert_eq!(back.params["background"], json!([0.0, 0.0, 1.0]));
    }

    #[test]
    fn filter_gallery_we_dont_model_is_kept_verbatim() {
        // A list with an effect the table doesn't know, an empty list, a non-list.
        let other = Descriptor::new("GEfc").with("GEfk", enumv("GEft", "Ctot")).with("GELv", Value::Boolean(true));
        for effects in [vec![chrome(4, 7, true), other], vec![]] {
            let item = gallery_item_with(effects);
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER);
            assert_eq!(item_for_filter(&f).unwrap(), item);
        }
        let odd = Descriptor::new("filterFX").with("Fltr", Value::Descriptor(Descriptor::new("GEfc").with("GEfs", Value::Integer(3))));
        assert_eq!(filter_from_item(&odd).command, UNSUPPORTED_FILTER);
        let bare = Descriptor::new("filterFX").with("filterID", Value::Integer(code(b"GEfc")));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
    }

    #[test]
    fn filter_gallery_without_psd_equivalent_is_reported() {
        for p in [
            json!({"effects": [{"params": {}}]}),
            json!({"effects": [{"filter": "chrome"}, {"params": {}}]}),
            json!({"effects": [{"filter": "chrome"}, {"filter": "noSuchEffect"}]}),
            json!({"effects": []}),
            json!({}),
            json!(null),
        ] {
            assert!(item_for_filter(&sf("filter.filterGallery", p.clone())).is_err(), "{p}");
        }
    }

    #[test]
    fn unwritable_filters_are_reported_not_fatal() {
        let stack = FilterStack {
            filters: vec![
                // Shear's curve isn't mapped to Reference's grid yet.
                sf("filter.distort.shear", json!({"amount": 40})),
                sf("filter.blur.gaussianBlur", json!({"radius": 2.0})),
                sf(UNSUPPORTED_FILTER, json!({"psd": "zz"})),
                sf("image.adjustments.levels", json!({"cyan": {"gamma": 2.0}})),
                sf("image.adjustments.shadowsHighlights", json!({"shadowAmount": 50})),
            ],
            ..Default::default()
        };
        let mut w = Vec::new();
        let d = filter_fx(&stack, "L", &mut w);
        assert_eq!(w.len(), 4, "{w:?}");
        let back = filter_stack(&d);
        assert_eq!(back.filters, vec![stack.filters[1].clone()]);
    }

    #[test]
    fn placed_blocks_parse_back() {
        let t = Affine { m: [0.5, 0.1, -0.1, 0.5, 10.0, 20.0] };
        let stack =
            FilterStack { enabled: false, filters: vec![sf("filter.blur.gaussianBlur", json!({"radius": 3.0}))], mask_enabled: false, mask_linked: true };
        let mut w = Vec::new();
        let spec = PlacedSpec {
            idnt: "id-1",
            placed: "pl-2",
            transform: t,
            perspective: None,
            size: (64.0, 32.0),
            dpi: 72.0,
            warp: None,
            filter_fx: Some(filter_fx(&stack, "L", &mut w)),
        };
        let sold = sold_bytes(None, &spec, &mut w);
        assert!(w.is_empty());
        assert_eq!(sold.len() % 4, 0);
        let p = parse_sold(&sold).unwrap();
        assert_eq!((p.idnt.as_str(), p.placed.as_str()), ("id-1", "pl-2"));
        for (a, b) in p.transform.m.iter().zip(t.m) {
            assert!((a - b).abs() < 1e-9);
        }
        assert_eq!(p.stack, Some(stack));
        let tb = photosplice_psd::TaggedBlock::new(*b"SoLd", sold.clone());
        tb.check_structure().unwrap();
        let pl = photosplice_psd::TaggedBlock::new(*b"PlLd", plld_bytes(&spec, &sold, &mut w));
        pl.check_structure().unwrap();
        // A template keeps its other keys; an unmoved transform keeps its exact quad.
        let mut tmpl = sold_descriptor(&sold).unwrap();
        tmpl.items.push((Id::new("extraKey"), Value::Integer(7)));
        let again = sold_bytes(Some(&tmpl), &PlacedSpec { filter_fx: None, ..spec }, &mut w);
        let d = sold_descriptor(&again).unwrap();
        assert_eq!(d.get("extraKey"), Some(&Value::Integer(7)));
        assert!(d.get("filterFX").is_none());
        assert_eq!(d.get("Trnf"), tmpl.get("Trnf"));
    }

    /// A Distort / Perspective placement goes out as its four corners (`Trnf`, `nonAffineTransform`)
    /// and comes back as the same projective map; an affine one reads back as no perspective.
    #[test]
    fn perspective_placement_round_trips_through_sold() {
        let h = photosplice_algo::transform::Homography::rect_to_quad([0.0, 0.0, 64.0, 32.0], [[10.0, 5.0], [80.0, 8.0], [70.0, 50.0], [12.0, 40.0]]).unwrap();
        let mut w = Vec::new();
        let mut spec = PlacedSpec {
            idnt: "id",
            placed: "pl",
            transform: Affine::IDENTITY,
            perspective: Some(h.0),
            size: (64.0, 32.0),
            dpi: 72.0,
            warp: None,
            filter_fx: None,
        };
        let sold = sold_bytes(None, &spec, &mut w);
        let back = crate::blocks::parse_smart_perspective(b"SoLd", &sold).expect("a projective placement");
        let n = |m: [f64; 9]| m.map(|v| v / m[8]);
        for (a, b) in n(back).iter().zip(n(h.0)) {
            assert!((a - b).abs() < 1e-9 * (1.0 + b.abs()), "{back:?} vs {:?}", h.0);
        }
        // Affine placements carry no perspective.
        spec.perspective = None;
        spec.transform = Affine { m: [2.0, 0.0, 0.0, 2.0, 5.0, 7.0] };
        let sold = sold_bytes(None, &spec, &mut w);
        assert_eq!(crate::blocks::parse_smart_perspective(b"SoLd", &sold), None);
        assert_eq!(crate::blocks::parse_smart_perspective(b"PlLd", &sold), None);
    }

    /// `quad_moved` compares the corners a template stores with the placement's: unchanged keeps
    /// the template's quad, a moved corner (affine or projective) or a missing quad rewrites it.
    #[test]
    fn quad_moved_detects_corner_changes() {
        let t = Affine { m: [1.0, 0.0, 0.0, 1.0, 3.0, 4.0] };
        let mut w = Vec::new();
        let mut spec = PlacedSpec { idnt: "id", placed: "pl", transform: t, perspective: None, size: (20.0, 10.0), dpi: 72.0, warp: None, filter_fx: None };
        let template = parse_sold(&sold_bytes(None, &spec, &mut w)).expect("parses").descriptor;
        assert!(!quad_moved(&template, &spec, spec.warp), "same placement");
        spec.transform = Affine { m: [1.0, 0.0, 0.0, 1.0, 3.5, 4.0] };
        assert!(quad_moved(&template, &spec, spec.warp), "moved half a pixel");
        spec.transform = t;
        spec.perspective =
            photosplice_algo::transform::Homography::rect_to_quad([0.0, 0.0, 20.0, 10.0], [[3.0, 4.0], [23.0, 4.0], [20.0, 12.0], [3.0, 14.0]]).map(|h| h.0);
        assert!(quad_moved(&template, &spec, spec.warp), "one corner moved (Distort)");
        assert!(quad_moved(&Descriptor::new("null"), &spec, spec.warp), "no stored quad");
    }

    /// Corrupted placed-layer data and filter descriptors never panic: they parse to something
    /// (unknown filters stay verbatim) or to nothing.
    #[test]
    fn mutated_placed_data_never_panics() {
        let stack = FilterStack {
            filters: vec![
                sf("filter.blur.gaussianBlur", json!({"radius": 3.0})),
                sf("image.adjustments.curves", json!({"points": [[0.0, 0.0], [255.0, 255.0]]})),
                sf("image.adjustments.levels", json!({"inBlack": 3, "inWhite": 250, "gamma": 1.1})),
            ],
            ..Default::default()
        };
        let mut w = Vec::new();
        let spec = PlacedSpec {
            idnt: "id",
            placed: "pl",
            transform: Affine::IDENTITY,
            perspective: None,
            size: (8.0, 8.0),
            dpi: 72.0,
            warp: None,
            filter_fx: Some(filter_fx(&stack, "L", &mut w)),
        };
        let sold = sold_bytes(None, &spec, &mut w);
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..3000 {
            let mut b = sold.clone();
            for _ in 0..1 + next() % 3 {
                let i = (next() as usize) % b.len();
                b[i] = next() as u8;
            }
            if let Some(p) = parse_sold(&b) {
                for f in p.stack.iter().flat_map(|s| &s.filters) {
                    let _ = item_for_filter(f);
                }
                let _ = sold_bytes(Some(&p.descriptor), &spec, &mut w);
            }
        }
    }

    /// `PlLd` carries the warp its `SoLd` carries: a warp kept from the file because the model
    /// reads it as none (here an identity custom mesh) is not written as `warpNone` in `PlLd`
    /// (Photoshop then showed no warp).
    #[test]
    fn plld_warp_follows_the_sold_warp() {
        use photosplice_geom::warp::BezierMesh;
        let bounds = [0.0, 0.0, 64.0, 64.0];
        let mut identity = Warp::preset(WarpStyle::Custom, 0.0, bounds);
        identity.mesh = Some(BezierMesh::identity(bounds, 1, 1));
        let mut w = Vec::new();
        let spec = PlacedSpec {
            idnt: "i",
            placed: "p",
            transform: Affine::IDENTITY,
            perspective: None,
            size: (64.0, 64.0),
            dpi: 72.0,
            warp: Some(&identity),
            filter_fx: None,
        };
        let tmpl = sold_descriptor(&sold_bytes(None, &spec, &mut w)).unwrap();
        assert_eq!(crate::blocks::warp_from_desc(get_desc(&tmpl, "warp").unwrap()), None, "the model holds no warp");
        let moved = PlacedSpec { transform: Affine { m: [1.0, 0.0, 0.0, 1.0, 1e-6, 0.0] }, warp: None, ..spec };
        let sold = sold_bytes(Some(&tmpl), &moved, &mut w);
        let plld = plld_bytes(&moved, &sold, &mut w);
        // plcL, version, Pascal id, page / pages / anti-alias / type, 8 doubles, warp version.
        let at = 8 + 1 + moved.idnt.len() + 16 + 64 + 4;
        let pl_warp = crate::blocks::parse_prefix_versioned(&plld[at..]).unwrap();
        assert_eq!(Some(&pl_warp), get_desc(&sold_descriptor(&sold).unwrap(), "warp"));
        assert_eq!(enum_of(&pl_warp, "warpStyle"), Some(&b"warpCustom"[..]));
        // Without a `SoLd` warp to follow, the model's warp is written.
        let plld = plld_bytes(&moved, &[], &mut w);
        assert_eq!(enum_of(&crate::blocks::parse_prefix_versioned(&plld[at..]).unwrap(), "warpStyle"), Some(&b"warpNone"[..]));
    }

    #[test]
    fn warps_are_written_and_read_back() {
        use photosplice_geom::warp::BezierMesh;
        let bounds = [0.0, 0.0, 60.0, 30.0];
        let mut custom = BezierMesh::identity(bounds, 1, 1);
        custom.points[15] = [67.0, 30.0];
        let mut multi = Warp::preset(WarpStyle::Custom, 0.0, bounds);
        let mut split = BezierMesh::identity(bounds, 2, 2);
        split.points[8][1] += 4.0;
        multi.mesh = Some(split);
        let mut arc = Warp::preset(WarpStyle::Arc, 40.0, bounds);
        arc.vertical = true;
        arc.h_distort = 10.0;
        let mut c = Warp::preset(WarpStyle::Custom, 0.0, bounds);
        c.mesh = Some(custom);
        for (w, back) in [(Some(arc.clone()), Some(arc)), (Some(c.clone()), Some(c)), (Some(multi.clone()), Some(multi)), (None, None)] {
            let mut warnings = Vec::new();
            let spec = PlacedSpec {
                idnt: "i",
                placed: "p",
                transform: Affine::IDENTITY,
                perspective: None,
                size: (60.0, 30.0),
                dpi: 72.0,
                warp: w.as_ref(),
                filter_fx: None,
            };
            let sold = sold_bytes(None, &spec, &mut warnings);
            assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), back);
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    /// A placed layer over a 50 × 25 source, at `transform`, with `warp`.
    fn placed<'a>(transform: Affine, warp: Option<&'a Warp>) -> PlacedSpec<'a> {
        PlacedSpec { idnt: "i", placed: "p", transform, perspective: None, size: (50.0, 25.0), dpi: 72.0, warp, filter_fx: None }
    }

    /// A 3 × 2 patch split warp over the 50 × 25 source with one interior control point pulled.
    fn split_warp() -> Warp {
        let mut mesh = BezierMesh::identity([0.0, 0.0, 50.0, 25.0], 3, 2);
        mesh.points[10 * 3 + 4][1] += 3.0;
        Warp::custom(mesh, [0.0, 0.0, 50.0, 25.0])
    }

    /// An imported `soLD` descriptor holding `warp` as Reference writes a split warp: a
    /// `quiltWarp` whose outer slices sit 0.6 px past the source, before a `warpNone` `warp`.
    fn reference_template(warp: &Warp) -> Descriptor {
        let mesh = warp.mesh.as_ref().expect("a mesh");
        let slices = |k: &str, knots: &[f64], len: f64| {
            let n = knots.len() - 1;
            let values = knots
                .iter()
                .enumerate()
                .map(|(i, u)| {
                    if i == 0 {
                        -0.6
                    } else if i == n {
                        len + 0.6
                    } else {
                        u * len
                    }
                })
                .collect::<Vec<_>>();
            let prefix = values.len() as u32;
            Value::ObjectArray(ObjectArray { prefix, body: Descriptor::new("UntF").with(k, Value::UnitFloats { unit: *b"#Pxl", values }) })
        };
        let Value::Descriptor(plain) = warp_desc(None, (50.0, 25.0), &mut Vec::new()) else { panic!("a descriptor") };
        let mut quilt = plain.clone();
        quilt.class_id = Id::new("quiltWarp");
        set(&mut quilt, "warpStyle", enumv("warpStyle", "warpCustom"));
        let envelope = Descriptor::new("customEnvelopeWarp")
            .with("quiltSliceX", slices("quiltSliceX", &mesh.us, 50.0))
            .with("quiltSliceY", slices("quiltSliceY", &mesh.vs, 25.0))
            .with("meshPoints", mesh_points(mesh));
        quilt = quilt
            .with("deformNumRows", Value::Integer(mesh.ny() as i32))
            .with("deformNumCols", Value::Integer(mesh.nx() as i32))
            .with("customEnvelopeWarp", Value::Descriptor(envelope));
        let mut d = sold_descriptor(&sold_bytes(None, &placed(Affine::IDENTITY, None), &mut Vec::new())).expect("a descriptor");
        let at = d.items.iter().position(|(k, _)| k.is("warp")).expect("a warp key");
        d.items.insert(at, (Id::new("quiltWarp"), Value::Descriptor(quilt)));
        d
    }

    fn sold_of(d: Descriptor) -> Vec<u8> {
        let mut out = b"soLD".to_vec();
        out.extend_from_slice(&4u32.to_be_bytes());
        out.extend(VersionedDescriptor::new(d).to_bytes());
        out
    }

    fn quilt_of(d: &Descriptor) -> Option<&Descriptor> {
        get_desc(d, "quiltWarp")
    }

    /// A split (multi-patch) custom warp is written as Reference writes it, a `quiltWarp` before a
    /// `warpNone` `warp`, and reads back with its mesh and its transform. Before, the warp was
    /// written as none while `Trnf` was still the image of its control-point box, so the layer
    /// came back stretched and shifted (ported from storytold/photocraft@f8d5345a).
    #[test]
    fn split_warp_round_trips_through_sold() {
        let mut mesh = BezierMesh::identity([0.0, 0.0, 50.0, 25.0], 2, 1);
        mesh.points[0] = [-10.0, -5.0];
        let warp = Warp::custom(mesh, [0.0, 0.0, 50.0, 25.0]);
        let transform = Affine { m: [2.0, 0.0, 0.0, 2.0, 120.0, 210.0] };
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &placed(transform, Some(&warp)), &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(crate::blocks::parse_smart(b"SoLd", &sold).1, transform);
        assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), Some(warp));
        let d = sold_descriptor(&sold).expect("a descriptor");
        let at = |key: &str| d.items.iter().position(|(k, _)| k.is(key));
        assert!(at("quiltWarp").expect("a quiltWarp") < at("warp").expect("a warp"));
        let plain = get_desc(&d, "warp").expect("a warp");
        assert_eq!(enum_of(plain, "warpStyle"), Some(&b"warpNone"[..]));
        assert!(plain.get("customEnvelopeWarp").is_none());
        let quilt = quilt_of(&d).expect("a quiltWarp");
        assert!(quilt.class_id.is("quiltWarp"));
        assert_eq!((quilt.get("deformNumCols"), quilt.get("deformNumRows")), (Some(&Value::Integer(7)), Some(&Value::Integer(4))));
        let env = get_desc(quilt, "customEnvelopeWarp").expect("an envelope");
        let prefix = |k: &str| match env.get(k) {
            Some(Value::ObjectArray(a)) => Some(a.prefix),
            _ => None,
        };
        assert_eq!((prefix("quiltSliceX"), prefix("quiltSliceY"), prefix("meshPoints")), (Some(3), Some(2), Some(28)));
    }

    /// A template's split warp is replaced along with its `warp`: a warp changed to Arc, to none,
    /// to one patch or to another mesh reads back as changed, not as the imported split warp.
    #[test]
    fn a_replaced_split_warp_does_not_come_back() {
        let bounds = [0.0, 0.0, 50.0, 25.0];
        let template = reference_template(&split_warp());
        let arc = Warp::preset(WarpStyle::Arc, 30.0, bounds);
        let mut one = BezierMesh::identity(bounds, 1, 1);
        one.points[5][0] += 2.0;
        let one = Warp::custom(one, bounds);
        let mut resplit = BezierMesh::identity(bounds, 2, 2);
        resplit.points[8][1] += 4.0;
        let resplit = Warp::custom(resplit, bounds);
        for w in [Some(arc), None, Some(one), Some(resplit)] {
            let mut warnings = Vec::new();
            let sold = sold_bytes(Some(&template), &placed(Affine::IDENTITY, w.as_ref()), &mut warnings);
            assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), w);
            let d = sold_descriptor(&sold).expect("a descriptor");
            assert_eq!(quilt_of(&d).is_some(), w.as_ref().is_some_and(|w| w.mesh.as_ref().is_some_and(|m| m.points.len() > 16)), "{w:?}");
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    /// An imported split warp that nothing changed keeps Reference's `quiltWarp` as stored when
    /// the layer is rewritten for something else (here a move); a mesh edited on the same grid
    /// keeps Reference's slices.
    #[test]
    fn an_imported_split_warp_keeps_reference_s_quilt() {
        let template = reference_template(&split_warp());
        let read = crate::blocks::parse_placed_warp(b"SoLd", &sold_of(template.clone())).expect("the split warp");
        let moved = Affine { m: [1.0, 0.0, 0.0, 1.0, 4.0, 0.0] };
        let sold = sold_bytes(Some(&template), &placed(moved, Some(&read)), &mut Vec::new());
        let d = sold_descriptor(&sold).expect("a descriptor");
        assert_eq!(d.get("quiltWarp"), template.get("quiltWarp"));
        assert_eq!(d.get("warp"), template.get("warp"), "the `warpNone` beside it stays as stored");
        assert_eq!(crate::blocks::parse_smart(b"SoLd", &sold).1, moved);
        let mut edited = read.clone();
        if let Some(m) = edited.mesh.as_mut() {
            m.points[12][0] += 1.5;
        }
        let sold = sold_bytes(Some(&template), &placed(Affine::IDENTITY, Some(&edited)), &mut Vec::new());
        assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), Some(edited));
        let slices = |d: &Descriptor| {
            let env = get_desc(quilt_of(d)?, "customEnvelopeWarp")?;
            Some((env.get("quiltSliceX").cloned(), env.get("quiltSliceY").cloned()))
        };
        assert_eq!(slices(&sold_descriptor(&sold).expect("a descriptor")), slices(&template));
    }

    /// The legacy `PlLd` record has no split warp: it stores none, with its corners framed by the
    /// source rect, so a reader of `PlLd` alone places the layer where its transform puts it.
    #[test]
    fn plld_of_a_split_warp_is_framed_by_the_source() {
        let warp = split_warp();
        let transform = Affine { m: [2.0, 0.0, 0.0, 2.0, 120.0, 210.0] };
        let spec = placed(transform, Some(&warp));
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &spec, &mut warnings);
        for beside in [&sold[..], &[]] {
            let plld = plld_bytes(&spec, beside, &mut warnings);
            assert_eq!(crate::blocks::parse_plld_warp(&plld), crate::blocks::PlldWarp::None);
            let (_, corners) = crate::blocks::parse_plld(&plld).expect("a record");
            assert_eq!(crate::blocks::plld_transform(&corners, Some((50.0, 25.0)), None).0, transform);
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A split warp of more patches along a side than a `quiltWarp` is read with (Warp Grid 64,
    /// then one more split) is written as no warp, with a message, framed by the source rect, so
    /// the layer reopens where it was. Before, its `quiltWarp` was refused on reopen while `Trnf`
    /// still framed its control box (ported from storytold/photocraft@f65cea0e).
    #[test]
    fn a_split_warp_past_the_quilt_limit_keeps_its_placement() {
        let mut mesh = BezierMesh::identity([0.0, 0.0, 50.0, 25.0], crate::blocks::QUILT_MAX_PATCHES, 1);
        assert!(mesh.split_u(0.005));
        mesh.points[0] = [-10.0, -5.0];
        let warp = Warp::custom(mesh, [0.0, 0.0, 50.0, 25.0]);
        let transform = Affine { m: [2.0, 0.0, 0.0, 2.0, 120.0, 210.0] };
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &placed(transform, Some(&warp)), &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(crate::blocks::parse_smart(b"SoLd", &sold).1, transform);
        assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), None);
        assert!(quilt_of(&sold_descriptor(&sold).expect("a descriptor")).is_none());
        // Over an imported split warp, the stale `quiltWarp` goes and the placement holds.
        let template = reference_template(&split_warp());
        let mut warnings = Vec::new();
        let sold = sold_bytes(Some(&template), &placed(transform, Some(&warp)), &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(crate::blocks::parse_smart(b"SoLd", &sold).1, transform);
        assert!(quilt_of(&sold_descriptor(&sold).expect("a descriptor")).is_none());
        // So does one this reader can't read, which Reference would still apply.
        let mut template = reference_template(&split_warp());
        let Some((_, Value::Descriptor(q))) = template.items.iter_mut().find(|(k, _)| k.is("quiltWarp")) else { panic!("a quiltWarp") };
        set(q, "deformNumRows", Value::Integer(0));
        let sold = sold_bytes(Some(&template), &placed(transform, Some(&warp)), &mut Vec::new());
        assert!(quilt_of(&sold_descriptor(&sold).expect("a descriptor")).is_none());
        // At the limit the split warp is still written.
        let mut mesh = BezierMesh::identity([0.0, 0.0, 50.0, 25.0], crate::blocks::QUILT_MAX_PATCHES, 1);
        mesh.points[0] = [-10.0, -5.0];
        let warp = Warp::custom(mesh, [0.0, 0.0, 50.0, 25.0]);
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &placed(transform, Some(&warp)), &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(crate::blocks::parse_smart(b"SoLd", &sold).1, transform);
        assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), Some(warp));
    }

    /// A regenerated `SoLd` (after Replace Contents, a move…) writes a cylinder back as
    /// `warpCylinder` and its seven values, not as no warp, and frames its control-point box with
    /// the quad, affine or projective, so import places it where it was.
    #[test]
    fn cylinder_warp_round_trips_through_sold() {
        let v = [100.0, 800.0, 900.0, 200.0, 0.3, 0.3, 0.5];
        let warp = Warp::cylinder(&v, [0.0, 0.0, 1000.0, 1000.0]).expect("a cylinder");
        let transform = Affine { m: [0.5, 0.0, 0.0, 0.5, 40.0, 30.0] };
        let mut spec =
            PlacedSpec { idnt: "i", placed: "p", transform, perspective: None, size: (1000.0, 1000.0), dpi: 72.0, warp: Some(&warp), filter_fx: None };
        let mut warnings = Vec::new();
        let sold = sold_bytes(None, &spec, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        let p = parse_sold(&sold).expect("parses");
        let Some(Value::Descriptor(w)) = p.descriptor.get("warp") else { panic!("no warp") };
        assert_eq!(crate::blocks::enum_of(w, "warpStyle"), Some(b"warpCylinder".as_slice()));
        let Some(Value::List(values)) = w.get("warpValues") else { panic!("no warpValues") };
        assert_eq!(values.iter().filter_map(|x| num(Some(x))).collect::<Vec<_>>(), v);
        assert!(w.get("customEnvelopeWarp").is_none());
        assert_eq!(crate::blocks::parse_placed_warp(b"SoLd", &sold), Some(warp.clone()));
        for (a, b) in p.transform.m.iter().zip(transform.m) {
            assert!((a - b).abs() < 1e-9, "{:?}", p.transform);
        }
        // The quad is the image of the control-point box, not of the source rect.
        let cb = warp.mesh.as_ref().expect("a cylinder").control_bounds();
        let Some(Value::List(q)) = p.descriptor.get("Trnf") else { panic!("no Trnf") };
        let q: Vec<f64> = q.iter().filter_map(|x| num(Some(x))).collect();
        let want = [cb[0], cb[1], cb[2], cb[1], cb[2], cb[3], cb[0], cb[3]].map(|c| 0.5 * c);
        for (i, (a, b)) in q.iter().zip(want).enumerate() {
            let shift = if i % 2 == 0 { 40.0 } else { 30.0 };
            assert!((a - (b + shift)).abs() < 1e-9, "corner {i}: {q:?}");
        }
        assert!(!quad_moved(&p.descriptor, &spec, spec.warp));
        // A projective placement comes back as the same map.
        let h = photosplice_algo::transform::Homography::rect_to_quad(cb, [[10.0, 20.0], [410.0, 60.0], [400.0, 480.0], [30.0, 520.0]]).expect("a cylinder");
        spec.perspective = Some(h.0);
        let sold = sold_bytes(None, &spec, &mut warnings);
        let back = crate::blocks::parse_smart_perspective(b"SoLd", &sold).expect("projective");
        let n = |m: [f64; 9]| m.map(|x| x / m[8]);
        for (a, b) in n(back).iter().zip(n(h.0)) {
            assert!((a - b).abs() < 1e-9 * (1.0 + b.abs()), "{back:?} vs {:?}", h.0);
        }
        let plld = plld_bytes(&spec, &sold, &mut warnings);
        assert_eq!(crate::blocks::parse_plld_warp(&plld), crate::blocks::PlldWarp::Warp(warp));
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn hex_and_uuid() {
        assert_eq!(from_hex(&to_hex(&[0, 1, 0xab, 0xff])), Some(vec![0, 1, 0xab, 0xff]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
        let u = uuid_from(b"x");
        assert_eq!(u.len(), 36);
        assert_eq!(u, uuid_from(b"x"));
        assert_ne!(u, uuid_from(b"y"));
    }

    // ---- Facet, Fragment, Solarize; Mezzotint, Color Halftone; Offset, Custom ----
    // (storytold/photocraft@7d36b417, @badfd6df, @d0899081; measured in Reference: applied through
    // Action Manager to a smart object, saved, `filterFX` read back.)

    /// A `filterFX` item holding `fltr` with filter id `id` and name `name`, as Reference writes
    /// a filter with options.
    fn named_item(id: &[u8; 4], name: &str, fltr: Descriptor) -> Descriptor {
        Descriptor::new("filterFX")
            .with("Nm  ", Value::Text(UnicodeString::new_nul(name)))
            .with("blendOptions", blend_options(&sf("", J::Null)))
            .with("enab", Value::Boolean(true))
            .with("hasoptions", Value::Boolean(true))
            .with("FrgC", rgbc(0.0))
            .with("BckC", rgbc(255.0))
            .with("Fltr", Value::Descriptor(fltr))
            .with("filterID", Value::Integer(code(id)))
    }

    /// Facet, Fragment and Solarize as Reference saves them: `hasoptions` false, no `Fltr`, only
    /// the four-char `filterID` (measured ids).
    #[test]
    fn reference_filters_without_options_open_editable_and_save_the_same() {
        for (command, id) in [("filter.pixelate.facet", 1180922912), ("filter.pixelate.fragment", 1181902701), ("filter.stylize.solarize", 1399616122)] {
            let item = Descriptor::new("filterFX")
                .with("Nm  ", Value::Text(UnicodeString::new_nul("Localized")))
                .with("blendOptions", Value::Descriptor(Descriptor::new("blendOptions").with("Opct", unit(b"#Prc", 60.0)).with("Md  ", enumv("BlnM", "Mltp"))))
                .with("enab", Value::Boolean(false))
                .with("hasoptions", Value::Boolean(false))
                .with("FrgC", rgbc(0.0))
                .with("BckC", rgbc(255.0))
                .with("filterID", Value::Integer(id));
            let f = filter_from_item(&Descriptor::from_bytes(&item.to_bytes()).unwrap());
            assert_eq!((f.command.as_str(), &f.params), (command, &json!({})));
            assert_eq!((f.visible, f.blend), (false, BlendMode::Multiply));
            assert!((f.opacity - 0.6).abs() < 1e-6);
            let d = item_for_filter(&f).unwrap();
            assert_eq!(d.get("hasoptions"), Some(&Value::Boolean(false)), "{command}");
            assert!(d.get("Fltr").is_none(), "{command}");
            assert_eq!(d.get("filterID"), Some(&Value::Integer(id)), "{command}");
        }
    }

    #[test]
    fn mezzotint_round_trips_every_type_and_reads_reference_shape() {
        for (code, ty) in MEZZOTINT_TYPES {
            let f = sf("filter.pixelate.mezzotint", json!({"type": ty}));
            let d = item_for_filter(&f).unwrap();
            assert_eq!(int(&d, "filterID"), Some(1_299_870_830));
            let fltr = get_desc(&d, "Fltr").unwrap();
            assert!(fltr.class_id.is("Mztn"));
            assert_eq!(enum_of(fltr, "MztT"), Some(code.as_bytes()));
            assert!(matches!(fltr.get("MztT"), Some(Value::Enumerated { type_id, .. }) if type_id.is("MztT")));
            assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), f, "{ty}");
        }
        // Measured: `{'_class': 'Mztn', 'MztT': 'MztT.CrsD'}` and `LngS`, filterID 1299870830.
        for (code, ty) in [("CrsD", "coarseDots"), ("LngS", "longStrokes")] {
            let item = named_item(b"Mztn", "Mezzotint...", Descriptor::new("Mztn").with("MztT", enumv("MztT", code)));
            let f = filter_from_item(&item);
            assert_eq!((f.command.as_str(), &f.params), ("filter.pixelate.mezzotint", &json!({"type": ty})));
        }
        // No type or an unknown type is Fine Dots, like the engine; the seed is not saved.
        for p in [json!({}), json!({"type": "sparkles"}), json!({"type": "fineDots", "seed": 77})] {
            let d = item_for_filter(&sf("filter.pixelate.mezzotint", p)).unwrap();
            let fltr = get_desc(&d, "Fltr").unwrap();
            assert_eq!(enum_of(fltr, "MztT"), Some(&b"FnDt"[..]));
            assert_eq!(fltr.items.len(), 1);
        }
    }

    #[test]
    fn color_halftone_round_trips_and_reads_reference_shape() {
        for p in [
            json!({"maxRadius": 8, "channel1": 108, "channel2": 162, "channel3": 90, "channel4": 45}),
            json!({"maxRadius": 4, "channel1": -360, "channel2": 0, "channel3": 360, "channel4": -45}),
            json!({"maxRadius": 127, "channel1": 1, "channel2": 2, "channel3": 3, "channel4": 4}),
        ] {
            let f = sf("filter.pixelate.colorHalftone", p);
            let d = item_for_filter(&f).unwrap();
            assert_eq!(int(&d, "filterID"), Some(1_131_180_616));
            let fltr = get_desc(&d, "Fltr").unwrap();
            assert!(fltr.class_id.is("ClrH"));
            for k in ["Rds ", "Ang1", "Ang2", "Ang3", "Ang4"] {
                assert!(matches!(fltr.get(k), Some(Value::Integer(_))), "{k} is a long");
            }
            assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), f);
        }
        // Measured: `{'_class': 'ClrH', 'Rds ': 6, 'Ang1': 10, 'Ang2': 20, 'Ang3': 30, 'Ang4': 40}`.
        let measured = Descriptor::new("ClrH")
            .with("Rds ", Value::Integer(6))
            .with("Ang1", Value::Integer(10))
            .with("Ang2", Value::Integer(20))
            .with("Ang3", Value::Integer(30))
            .with("Ang4", Value::Integer(40));
        let item = named_item(b"ClrH", "Color Halftone...", measured.clone());
        let f = filter_from_item(&item);
        assert_eq!(f.command, "filter.pixelate.colorHalftone");
        assert_eq!(f.params, json!({"maxRadius": 6, "channel1": 10, "channel2": 20, "channel3": 30, "channel4": 40}));
        assert_eq!(get_desc(&item_for_filter(&f).unwrap(), "Fltr"), Some(&measured));
        // Defaults and hostile values write longs within the dialog's ranges.
        let d = item_for_filter(&sf("filter.pixelate.colorHalftone", json!({"maxRadius": f64::NAN, "channel1": 1e12, "channel2": -1e12, "channel3": "x"})))
            .unwrap();
        let fltr = get_desc(&d, "Fltr").unwrap();
        let got: Vec<_> = ["Rds ", "Ang1", "Ang2", "Ang3", "Ang4"].iter().map(|k| int(fltr, k)).collect();
        assert_eq!(got, [Some(8), Some(360), Some(-360), Some(90), Some(45)]);
    }

    #[test]
    fn malformed_pixelate_filters_stay_verbatim() {
        let mz = |v: Value| Descriptor::new("Mztn").with("MztT", v);
        let ch = |rds: Value, ang1: Value| {
            Descriptor::new("ClrH").with("Rds ", rds).with("Ang1", ang1).with("Ang2", Value::Integer(20)).with("Ang3", Value::Integer(30)).with("Ang4", Value::Integer(40))
        };
        let cases = [
            named_item(b"Mztn", "Mezzotint...", Descriptor::new("Mztn")),
            named_item(b"Mztn", "Mezzotint...", mz(enumv("MztT", "Sprk"))),
            named_item(b"Mztn", "Mezzotint...", mz(Value::Integer(1))),
            named_item(b"ClrH", "Color Halftone...", Descriptor::new("ClrH")),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Double(6.0), Value::Integer(10))),
            named_item(b"ClrH", "Color Halftone...", ch(unit(b"#Pxl", 6.0), Value::Integer(10))),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Integer(3), Value::Integer(10))),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Integer(128), Value::Integer(10))),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Integer(6), Value::Integer(361))),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Integer(6), Value::Integer(i32::MIN))),
            named_item(b"ClrH", "Color Halftone...", ch(Value::Integer(6), Value::Double(f64::NAN))),
        ];
        for item in cases {
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{:?}", get_desc(&item, "Fltr"));
            // Written back with its own settings (compared as bytes: a NaN setting is not equal
            // to itself).
            let back = item_for_filter(&f).unwrap();
            let fltr = |d: &Descriptor| get_desc(d, "Fltr").map(Descriptor::to_bytes);
            assert_eq!((fltr(&back), int(&back, "filterID")), (fltr(&item), int(&item, "filterID")));
        }
        // Without a `Fltr` the filter has no settings to read: kept verbatim too.
        let bare = Descriptor::new("filterFX").with("filterID", Value::Integer(code(b"ClrH")));
        assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
    }

    /// Reference's default Custom kernel: a 3 × 3 sharpen centred in the 5 × 5.
    const SHARPEN: [i32; 25] = [0, 0, 0, 0, 0, 0, 0, -1, 0, 0, 0, -1, 5, -1, 0, 0, 0, -1, 0, 0, 0, 0, 0, 0, 0];

    fn offset_fltr(h: Value, v: Value, fill: Value) -> Descriptor {
        Descriptor::new("Ofst").with("Hrzn", h).with("Vrtc", v).with("Fl  ", fill)
    }

    fn custom_fltr(scale: Value, offset: Value, m: Vec<Value>) -> Descriptor {
        Descriptor::new("Cstm").with("Scl ", scale).with("Ofst", offset).with("Mtrx", Value::List(m))
    }

    fn longs(m: &[i32]) -> Vec<Value> {
        m.iter().map(|v| Value::Integer(*v)).collect()
    }

    #[test]
    fn offset_round_trips_every_fill_mode() {
        for (fill, ours) in OFFSET_FILL {
            for (h, v) in [(0, 0), (12, -7), (5, 3), (i32::MIN, i32::MAX)] {
                let f = sf("filter.other.offset", json!({"horizontal": h, "vertical": v, "undefinedAreas": ours}));
                let d = item_for_filter(&f).unwrap();
                assert_eq!(*get_desc(&d, "Fltr").unwrap(), offset_fltr(Value::Integer(h), Value::Integer(v), enumv("FlMd", fill)));
                assert_eq!(int(&d, "filterID"), Some(1_332_114_292));
                assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), f);
            }
        }
        // The measured descriptors (Wrap 0/0, Set to Background 12/−7, Repeat 5/3) open as Offset
        // and are written back exactly.
        for (h, v, fill, ours) in [(0, 0, "Wrp ", "wrap"), (12, -7, "Bckg", "transparent"), (5, 3, "Rpt ", "repeat")] {
            let item = named_item(b"Ofst", "Offset...", offset_fltr(Value::Integer(h), Value::Integer(v), enumv("FlMd", fill)));
            let f = filter_from_item(&item);
            assert_eq!((f.command.as_str(), &f.params), ("filter.other.offset", &json!({"horizontal": h, "vertical": v, "undefinedAreas": ours})));
            assert_eq!(item_for_filter(&f).unwrap(), item);
        }
        // No params: 0, 0, Wrap Around (the engine's defaults); fractional pixels round.
        let d = item_for_filter(&sf("filter.other.offset", json!({}))).unwrap();
        assert_eq!(*get_desc(&d, "Fltr").unwrap(), offset_fltr(Value::Integer(0), Value::Integer(0), enumv("FlMd", "Wrp ")));
        let d = item_for_filter(&sf("filter.other.offset", json!({"horizontal": 2.6, "vertical": 3e12, "undefinedAreas": "bogus"}))).unwrap();
        assert_eq!(*get_desc(&d, "Fltr").unwrap(), offset_fltr(Value::Integer(3), Value::Integer(i32::MAX), enumv("FlMd", "Wrp ")));
    }

    #[test]
    fn custom_round_trips_and_reads_reference_shape() {
        let full: Vec<i32> = (0..25).map(|i| i * 83 - 999).collect();
        for (kernel, scale, offset) in [(SHARPEN.to_vec(), 1, 0), (full, 9999, -9999), (vec![999; 25], 1, 9999)] {
            let f = sf("filter.other.custom", json!({"kernel": kernel, "scale": scale, "offset": offset}));
            let d = item_for_filter(&f).unwrap();
            assert_eq!(*get_desc(&d, "Fltr").unwrap(), custom_fltr(Value::Integer(scale), Value::Integer(offset), longs(&kernel)));
            assert_eq!(int(&d, "filterID"), Some(1_131_639_917));
            assert_eq!(filter_from_item(&Descriptor::from_bytes(&d.to_bytes()).unwrap()), f);
        }
        // The measured descriptors (the default sharpen; a blur at Scale 2, Offset 10).
        let blur = [0, 0, 0, 0, 0, 0, 1, 2, 1, 0, 0, 2, 4, 2, 0, 0, 1, 2, 1, 0, 0, 0, 0, 0, 0];
        for (kernel, scale, offset) in [(SHARPEN, 1, 0), (blur, 2, 10)] {
            let item = named_item(b"Cstm", "Custom...", custom_fltr(Value::Integer(scale), Value::Integer(offset), longs(&kernel)));
            let f = filter_from_item(&item);
            assert_eq!((f.command.as_str(), &f.params), ("filter.other.custom", &json!({"kernel": kernel, "scale": scale, "offset": offset})));
            assert_eq!(item_for_filter(&f).unwrap(), item);
        }
        // Written as the engine reads it: no kernel is the identity, short kernels pad with 0,
        // out-of-range values clamp; fractions have no PSD equivalent.
        let fltr = |p: J| get_desc(&item_for_filter(&sf("filter.other.custom", p)).unwrap(), "Fltr").cloned().unwrap();
        let mut id = [0; 25];
        id[12] = 1;
        assert_eq!(fltr(json!({})), custom_fltr(Value::Integer(1), Value::Integer(0), longs(&id)));
        let mut short = [0; 25];
        short[0] = 3;
        short[1] = -999;
        assert_eq!(fltr(json!({"kernel": [3, -5000], "scale": 0, "offset": 20000})), custom_fltr(Value::Integer(1), Value::Integer(9999), longs(&short)));
        for p in [json!({"kernel": [0.5]}), json!({"scale": 1.5}), json!({"offset": -0.25})] {
            assert!(item_for_filter(&sf("filter.other.custom", p.clone())).is_err(), "{p}");
        }
    }

    #[test]
    fn malformed_offset_and_custom_are_kept_verbatim() {
        let i = Value::Integer;
        let mut wrong_type = longs(&SHARPEN);
        wrong_type[3] = Value::Double(1.0);
        let cases = [
            named_item(b"Ofst", "Offset...", offset_fltr(i(1), i(2), enumv("FlMd", "Xxxx"))),
            named_item(b"Ofst", "Offset...", offset_fltr(i(1), i(2), Value::Integer(1))),
            named_item(b"Ofst", "Offset...", offset_fltr(Value::Double(1.5), i(2), enumv("FlMd", "Wrp "))),
            named_item(b"Ofst", "Offset...", offset_fltr(i(1), unit(b"#Pxl", f64::NAN), enumv("FlMd", "Wrp "))),
            named_item(b"Ofst", "Offset...", Descriptor::new("Ofst").with("Hrzn", i(1)).with("Fl  ", enumv("FlMd", "Wrp "))),
            named_item(b"Ofst", "Offset...", Descriptor::new("Ofst")),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), i(0), longs(&SHARPEN[..24]))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), i(0), longs(&[0; 26]))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), i(0), wrong_type)),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), i(0), longs(&[1000; 25]))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(0), i(0), longs(&SHARPEN))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(10_000), i(0), longs(&SHARPEN))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), i(-10_000), longs(&SHARPEN))),
            named_item(b"Cstm", "Custom...", custom_fltr(Value::Double(f64::NAN), i(0), longs(&SHARPEN))),
            named_item(b"Cstm", "Custom...", custom_fltr(i(1), unit(b"#Pxl", 1.0), longs(&SHARPEN))),
            named_item(b"Cstm", "Custom...", Descriptor::new("Cstm").with("Scl ", i(1)).with("Ofst", i(0)).with("Mtrx", i(5))),
            named_item(b"Cstm", "Custom...", Descriptor::new("Cstm").with("Scl ", i(1)).with("Mtrx", Value::List(longs(&SHARPEN)))),
            named_item(b"Cstm", "Custom...", Descriptor::new("Cstm")),
        ];
        for item in cases {
            let f = filter_from_item(&item);
            assert_eq!(f.command, UNSUPPORTED_FILTER, "{item:?}");
            assert_eq!(item_for_filter(&f).unwrap().to_bytes(), item.to_bytes(), "kept byte for byte");
        }
        for id in [b"Ofst", b"Cstm"] {
            let bare = Descriptor::new("filterFX").with("filterID", Value::Integer(code(id)));
            assert_eq!(filter_from_item(&bare).command, UNSUPPORTED_FILTER);
        }
    }

    /// Average, Clouds, Difference Clouds, Fibers and Spatter in the shapes Reference 28 saves
    /// them (kit 100): Average and the clouds with no `Fltr` (the clouds draw in the entry's
    /// colours and keep no seed), Fibers with its seed, Spatter run from its own menu item in a
    /// `Spt ` filter. Each opens as ours and saves back as it came, the clouds' colours and
    /// Fibers' seed included.
    #[test]
    fn average_clouds_fibers_and_spatter_open_and_save_as_reference_writes_them() {
        let colour = |r: f64, g: f64, b: f64| Value::Descriptor(Descriptor::new("RGBC").with("Rd  ", Value::Double(r)).with("Grn ", Value::Double(g)).with("Bl  ", Value::Double(b)));
        let bare = |name: &str, id: &[u8; 4]| {
            Descriptor::new("filterFX")
                .with("Nm  ", Value::Text(UnicodeString::new_nul(name)))
                .with("blendOptions", blend_options(&sf("", J::Null)))
                .with("enab", Value::Boolean(true))
                .with("hasoptions", Value::Boolean(false))
                .with("FrgC", colour(20.0, 120.0, 200.0))
                .with("BckC", colour(250.0, 240.0, 10.0))
                .with("filterID", Value::Integer(code(id)))
        };
        assert_eq!((code(b"Avrg"), code(b"Clds"), code(b"DfrC"), code(b"Fbrs"), code(b"Spt ")), (1_098_281_575, 1_131_177_075, 1_147_564_611, 1_180_856_947, 1_399_878_688));
        let avg = filter_from_item(&bare("Average", b"Avrg"));
        assert_eq!((avg.command.as_str(), &avg.params), ("filter.blur.average", &json!({})));
        let (fg, bg) = (json!([20.0 / 255.0, 120.0 / 255.0, 200.0 / 255.0, 1.0]), json!([250.0 / 255.0, 240.0 / 255.0, 10.0 / 255.0, 1.0]));
        for (name, id, command) in [("Clouds", b"Clds", "filter.render.clouds"), ("Difference Clouds", b"DfrC", "filter.render.differenceClouds")] {
            let f = filter_from_item(&bare(name, id));
            assert_eq!((f.command.as_str(), &f.params), (command, &json!({"foreground": fg, "background": bg})));
            let out = item_for_filter(&f).unwrap();
            assert!(out.get("Fltr").is_none() && get_desc(&out, "FrgC").and_then(|d| px(d, "Grn ")) == Some(120.0), "{out:?}");
            // Our seed has no PSD place; it is not written.
            assert!(item_for_filter(&sf(command, json!({"seed": 7}))).is_ok());
            assert!(item_for_filter(&sf(command, json!({"scale": 2}))).is_err());
        }
        let fibers = stylize_item(b"Fbrs", Descriptor::new("Fbrs").with("Vrnc", Value::Integer(12)).with("Strg", Value::Integer(6)).with("RndS", Value::Integer(12345)));
        let f = filter_from_item(&fibers);
        assert_eq!(f.command, "filter.render.fibers");
        assert_eq!((f.params["variance"].as_i64(), f.params["strength"].as_i64(), f.params["seed"].as_u64()), (Some(12), Some(6), Some(12345)));
        assert_eq!(get_desc(&item_for_filter(&f).unwrap(), "Fltr").map(Descriptor::to_bytes), get_desc(&fibers, "Fltr").map(Descriptor::to_bytes));
        // Out of the dialog's range, Fibers stays verbatim.
        let wild = stylize_item(b"Fbrs", Descriptor::new("Fbrs").with("Vrnc", Value::Integer(900)).with("Strg", Value::Integer(6)).with("RndS", Value::Integer(1)));
        assert_eq!(filter_from_item(&wild).command, UNSUPPORTED_FILTER);
        let spatter = filter_from_item(&stylize_item(b"Spt ", Descriptor::new("Spt ").with("SprR", Value::Integer(15)).with("Smth", Value::Integer(8))));
        assert_eq!(spatter.command, "filter.filterGallery");
        assert_eq!(spatter.params["effects"][0], json!({"filter": "spatter", "params": {"sprayRadius": 15.0, "smoothness": 8.0}}));
        assert!(item_for_filter(&spatter).is_ok());
    }
}
