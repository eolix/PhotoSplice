//! PSD/PSB → [`Document`].

use std::sync::Arc;

use photosplice_color::{BlendMode, ColorMode, PixelFormat, SampleType};
use photosplice_doc::{
    AlphaChannel, Document, Effects, FillCache, Group, Layer, LayerContent, LayerMask, ShapeLayer, SmartContentsId, SmartObject, SmartSource, TextLayer,
};
use photosplice_geom::{Rect, Size, TILE_SIZE};
use photosplice_psd::layer::{CHANNEL_REAL_USER_MASK, CHANNEL_TRANSPARENCY, CHANNEL_USER_MASK};
use photosplice_psd::resources::ids;
use photosplice_psd::tagged::BlockData;
use photosplice_psd::{ColorMode as PsdMode, LayerNode, LayerRecord, PsdFile, TaggedBlock};
use photosplice_raster::Surface;

use crate::adjust_map::{self, ADJUSTMENT_KEYS};
use crate::blocks;
use crate::pixels::{interleave, max_sample, sample_for_depth, zero_sample};

/// Resources that are mapped to document fields or regenerated on export.
pub(crate) const MAPPED_RESOURCES: [u16; 20] = [
    ids::GLOBAL_ANGLE,
    // Indexed colour: the palette's colour count and transparent index (into `ColorTable`).
    crate::flat_modes::COLOR_COUNT,
    crate::flat_modes::TRANSPARENCY_INDEX,
    ids::GLOBAL_ALTITUDE,
    ids::RESOLUTION_INFO,
    ids::ICC_PROFILE,
    ids::XMP,
    ids::EXIF,
    ids::VERSION_INFO,
    ids::THUMBNAIL,
    ids::THUMBNAIL_PS4,
    ids::LAYER_STATE,
    ids::LAYER_GROUP_INFO,
    1032, // grid and guides
    1045, // unicode alpha names
    1006, // pascal alpha names
    1069, // layer selection ids
    1072, // layer group(s) enabled id
    crate::channel_map::DISPLAY_INFO,
    crate::channel_map::QUICK_MASK_INFO,
];

/// Blocks regenerated from document fields on export; not kept in
/// `Layer::psd_blocks`.
pub(crate) const REGENERATED: [&[u8; 4]; 9] = [b"luni", b"lyid", b"lsct", b"lsdk", b"iOpa", b"lspf", b"lclr", b"lfx2", b"lfxs"];

pub(crate) struct Ctx<'a> {
    pub file: &'a PsdFile,
    pub fmt: PixelFormat,
    pub mask_fmt: PixelFormat,
    pub cc: usize,
    pub cmyk: bool,
    pub warnings: Vec<String>,
    /// The import lost source data that cannot be written back to PSD/PSB: a save must not
    /// replace the damaged original (storytold/photocraft@aa1a77b9).
    pub unsafe_for_editing: bool,
    /// Document resolution (type sizes are converted to points with it).
    pub dpi: f32,
    /// The parsed `Txt2` block (type settings EngineData lacks, e.g. optical kerning).
    pub txt2: Option<photosplice_text::engine_data::Value>,
    /// Smart-filter caches from the global `FEid`/`FXid` blocks (filter masks, by placed id).
    pub filter_effects: Vec<photosplice_psd::filter_effects::FilterEffectsItem>,
    /// Placed layers naming the same source share editable contents, not their placement.
    pub smart_contents: std::collections::HashMap<String, SmartContentsId>,
    /// Source sizes of `PlLd`-only placed layers, by source id (read once per embedded file).
    pub plld_sizes: std::collections::HashMap<String, Option<(f64, f64)>>,
    /// Cancellation and progress for background opens (checked per layer record).
    pub ctl: photosplice_raster::Interrupt<'a>,
    /// Layer records decoded so far, out of `total` (progress).
    pub done: usize,
    pub total: usize,
    /// The document's patterns (shapes rendered here paint pattern fills and strokes with them).
    pub patterns: Vec<photosplice_doc::Pattern>,
}

fn doc_mode(m: PsdMode) -> Option<ColorMode> {
    Some(match m {
        PsdMode::Bitmap => ColorMode::Bitmap,
        PsdMode::Grayscale => ColorMode::Grayscale,
        PsdMode::Indexed => ColorMode::Indexed,
        PsdMode::Rgb => ColorMode::Rgb,
        PsdMode::Cmyk => ColorMode::Cmyk,
        PsdMode::Multichannel => ColorMode::Multichannel,
        PsdMode::Duotone => ColorMode::Duotone,
        PsdMode::Lab => ColorMode::Lab,
        PsdMode::Unknown(_) => return None,
    })
}

// Real-mask metadata without a -3 channel still selects the synthetic -2 mask.
fn selected_real_mask(rec: &LayerRecord) -> Option<photosplice_psd::RealMask> {
    rec.channel(CHANNEL_REAL_USER_MASK)?;
    rec.layer_mask()?.real
}

/// The (density, feather) a shape layer's mask parameters give its path, which is its vector
/// mask: (1, 0) without them.
fn shape_mask_params(rec: &LayerRecord) -> (f32, f32) {
    let p = rec.layer_mask().and_then(|m| m.parameters);
    let density = p.and_then(|p| p.vector_density).map_or(1.0, |d| f32::from(d) / 255.0);
    let feather = p.and_then(|p| p.vector_feather).filter(|f| f.is_finite()).map_or(0.0, |f| (f as f32).clamp(0.0, 1000.0));
    (density, feather)
}

/// The fill of a plain shape layer (fill block + vector path, no stroke) to import as a fill layer
/// with a vector mask: when its mask parameters give the vector mask a density below 100 % or a
/// feather (`.1` true), or when it fills with a pattern. A soft one renders exactly as before the
/// shape model had a density and feather (the compositor's vector mask, the fill unquantized:
/// psd-tools layer_mask_data.psd); stroked soft shapes stay shapes with that density and feather.
fn soft_shape_fill(rec: &LayerRecord, has_vector: bool, fill_key: Option<&[u8; 4]>) -> Option<(photosplice_doc::Fill, bool)> {
    if !has_vector || rec.block(b"vstk").is_some() || rec.block(b"vscg").is_some() {
        return None;
    }
    let k = fill_key?;
    let fill = rec.block(k).and_then(|b| blocks::parse_fill(k, &b.data))?;
    let p = rec.layer_mask().and_then(|m| m.parameters);
    let soft = p.is_some_and(|p| p.vector_density.is_some_and(|d| d < 255) || p.vector_feather.is_some_and(|f| f > 0.0));
    // A pattern-filled shape can't be rasterized on its own (the compositor resolves the
    // document's patterns for fill layers), and its stored pixels may be the unclipped fill
    // (our export writes fill layers so): it is a pattern fill layer seen through its vector
    // mask (storytold/photocraft@9b0c6c4d). Returns the fill and whether the mask is soft.
    let pattern = matches!(fill, photosplice_doc::Fill::Pattern { .. });
    (soft || pattern).then_some((fill, soft))
}

/// Divides `vm`'s coverage out of `s`'s alpha (at most 1; untouched where the path covers
/// nothing, which the vector mask hides anyway), or multiplies it back in (`unclip` false, as
/// Reference stores a pattern fill: export). Dividing what multiplying wrote gives it back.
pub(crate) fn vector_mask_alpha(s: &mut Surface, vm: &photosplice_doc::VectorMask, unclip: bool) {
    if !s.format().alpha {
        return;
    }
    let r = s.content_bounds();
    if r.is_empty() {
        return;
    }
    let n = s.channels();
    let cov = photosplice_vector::vector_mask_values(vm, r);
    let mut px = s.read_region(r);
    for (p, c) in px.chunks_exact_mut(n).zip(&cov) {
        if let Some(a) = p.last_mut() {
            if !unclip {
                *a *= c.clamp(0.0, 1.0);
            } else if *c > 1e-4 {
                *a = (*a / c).min(1.0);
            }
        }
    }
    s.write_region(r, &px);
}

/// Where a placed layer's source goes: read from `SoLd`/`SoLE`, or from a CS2 `PlLd` record.
/// An empty `id` leaves the contents unavailable (the stored pixels stay the rendering).
#[derive(Default)]
struct Placement {
    id: String,
    transform: photosplice_geom::Affine,
    perspective: Option<[f64; 9]>,
    warp: Option<photosplice_geom::warp::Warp>,
}

impl Ctx<'_> {
    fn warn(&mut self, s: impl Into<String>) {
        self.warnings.push(s.into());
    }

    /// [`Self::warn`] for source data the import could not read (see `unsafe_for_editing`).
    fn warn_unreadable_data(&mut self, s: impl Into<String>) {
        self.unsafe_for_editing = true;
        self.warn(s);
    }

    /// Source id, transform, (Distort/Perspective) projective placement and warp of a placed
    /// layer that has only a `PlLd` block, as CS2 and older write it. `PlLd` stores the placed
    /// corners but not the source size, which comes from the embedded file
    /// (storytold/photocraft@0002d861).
    fn plld_placement(&mut self, data: &[u8], name: &str) -> Placement {
        let Some((id, p)) = blocks::parse_plld(data) else {
            self.warn(format!("layer \"{name}\": its placed-layer data (PlLd) could not be read; the smart object's contents are unavailable"));
            return Placement::default();
        };
        let warp = match blocks::parse_plld_warp(data) {
            blocks::PlldWarp::None => None,
            blocks::PlldWarp::Warp(w) => Some(w),
            blocks::PlldWarp::Unreadable => {
                // Re-rendering from the source would unwarp the layer: keep it as saved (its
                // warped pixels).
                self.warn(format!(
                    "layer \"{name}\": its smart object warp (PlLd) could not be read; the layer keeps its warped pixels but its contents are unavailable"
                ));
                return Placement::default();
            }
        };
        let (file, ctl) = (self.file, self.ctl);
        let size = *self
            .plld_sizes
            .entry(id.clone())
            .or_insert_with(|| crate::linked::source_size_in_blocks(file.global_blocks.iter().map(|b| (&b.key, b.data.as_slice())), &id, &ctl));
        // Without the source (missing or unreadable), it is taken as placed at 100 %.
        let (transform, perspective) = blocks::plld_transform(&p, size, warp.as_ref());
        Placement { id, transform, perspective, warp }
    }

    fn channel_plane(&mut self, rec: &LayerRecord, id: i16, name: &str) -> Option<Vec<u8>> {
        rec.channel(id)?;
        match rec.decode_channel(id, self.file.header.depth, self.file.header.version) {
            Ok(p) => Some(p),
            Err(e) => {
                self.warn_unreadable_data(format!("layer \"{name}\": channel {id} could not be decoded ({e}); treated as empty"));
                None
            }
        }
    }

    /// [`Self::channel_plane`] without the warnings sink, so a layer's channels decode
    /// concurrently (their RLE rows are the bulk of the open time on full-canvas layers).
    fn channel_plane_decoded(&self, rec: &LayerRecord, id: i16) -> Option<Vec<u8>> {
        rec.channel(id)?;
        rec.decode_channel(id, self.file.header.depth, self.file.header.version).ok()
    }

    fn record_surface(&mut self, rec: &LayerRecord, name: &str) -> Surface {
        let r = rec.rect;
        if r.is_empty() || r.size().is_err() {
            return Surface::new(self.fmt);
        }
        let (w, h) = r.size().unwrap_or((0, 0));
        let s = self.fmt.sample;
        let ids: Vec<i16> = (0..self.cc as i16).chain([CHANNEL_TRANSPARENCY]).collect();
        let planes: Vec<Option<Vec<u8>>> = if cfg!(target_arch = "wasm32") {
            ids.iter().map(|&id| self.channel_plane(rec, id, name)).collect()
        } else {
            // The channels decode independently; their RLE rows are the bulk of the open
            // time for full-canvas layers, so they run side by side and the warnings land
            // in the same order afterwards.
            // par_map reuses the crate's worker pool (one OS thread per channel per layer
            // would spawn thousands on a file with many layers).
            let decoded: Vec<Option<Vec<u8>>> = crate::pixels::par_map(ids.to_vec(), |id| self.channel_plane_decoded(rec, id));
            let mut planes: Vec<Option<Vec<u8>>> = Vec::with_capacity(decoded.len());
            for (&id, p) in ids.iter().zip(decoded) {
                if p.is_none() && rec.channel(id).is_some() {
                    self.warn_unreadable_data(format!("layer \"{name}\": channel {id} could not be decoded; treated as empty"));
                }
                planes.push(p);
            }
            planes
        };
        // A channel that is in the file but could not be decoded leaves the layer empty, as the
        // warning says. Filling in for it would paint an opaque black layer over the document.
        if ids.iter().zip(planes.iter()).any(|(&id, p)| p.is_none() && rec.channel(id).is_some()) {
            return Surface::new(self.fmt);
        }
        // Only decoded channel data justifies a buffer: the decoders bound their output by the
        // bytes in the file, but a bare rectangle can declare 300000² pixels in a few bytes (#755).
        if planes.iter().all(Option::is_none) {
            self.warn_unreadable_data(format!("layer \"{name}\": no channel data for its {w}x{h} bounds; treated as empty"));
            return Surface::new(self.fmt);
        }
        let refs: Vec<Option<&[u8]>> = planes.iter().map(|p| p.as_deref()).collect();
        let mut fill: Vec<Vec<u8>> = vec![zero_sample(s); self.cc];
        fill.push(max_sample(s));
        let mut invert = vec![self.cmyk; self.cc];
        invert.push(false);
        let mut bytes = interleave(&refs, &fill, w * h, s, &invert);
        if self.fmt.mode == ColorMode::Lab && s == SampleType::U16 {
            crate::pixels::lab16_chroma(&mut bytes, self.cc + 1, true);
        }
        let mut surf = Surface::from_interleaved(self.fmt, Rect::new(r.left, r.top, r.right, r.bottom), &bytes);
        surf.prune();
        surf
    }

    fn record_mask(&mut self, rec: &LayerRecord, name: &str) -> Option<LayerMask> {
        let m = rec.layer_mask()?;
        let (id, rect, default, flags) = match selected_real_mask(rec) {
            Some(real) => (CHANNEL_REAL_USER_MASK, real.rect, real.background, real.flags),
            // Flag bit 3, white everywhere: a mask rendered from other data that hides nothing.
            // Reference counts it as no user mask (psd-tools 2layer_8ele_tblocks: its
            // adjustment layer has none, where writing it back gave it an empty white one).
            _ if m.flags & 8 != 0 && m.rect.is_empty() && m.default_color == 255 => return None,
            _ => {
                rec.channel(CHANNEL_USER_MASK)?;
                (CHANNEL_USER_MASK, m.rect, m.default_color, m.flags)
            }
        };
        let mut surface = Surface::with_default(self.mask_fmt, &[f32::from(default) / 255.0]);
        if !rect.is_empty()
            && let Ok((w, h)) = rect.size()
            && let Some(plane) = self.channel_plane(rec, id, name)
        {
            let s = self.mask_fmt.sample;
            let bytes = interleave(&[Some(&plane)], &[zero_sample(s)], w * h, s, &[false]);
            surface.write_interleaved(Rect::new(rect.left, rect.top, rect.right, rect.bottom), &bytes);
            surface.prune();
        }
        let params = m.parameters;
        Some(LayerMask {
            surface,
            enabled: flags & 2 == 0,
            linked: flags & 1 == 0,
            density: params.and_then(|p| p.user_density).map_or(1.0, |d| f32::from(d) / 255.0),
            feather: params.and_then(|p| p.user_feather).map_or(0.0, |f| f as f32),
        })
    }

    /// The filter mask of the smart object whose `placed` id is `placed`, from the `FEid` cache:
    /// document coordinates, white beyond its bounds (`filterMaskExtendWithWhite`). An all-white
    /// mask is no mask.
    fn filter_mask(&mut self, placed: &str, stack: &crate::smart_map::FilterStack, name: &str) -> Option<LayerMask> {
        let item = self.filter_effects.iter().find(|i| i.id == placed)?;
        match crate::smart_map::mask_from_item(item, self.mask_fmt.sample, stack) {
            Ok(m) => m,
            Err(e) => {
                self.warn(format!("layer \"{name}\": {e}; the filter mask was ignored"));
                None
            }
        }
    }

    fn apply_common(&mut self, l: &mut Layer, rec: &LayerRecord, blend_override: Option<photosplice_psd::BlendMode>) {
        l.visible = rec.is_visible();
        l.opacity = f32::from(rec.opacity) / 255.0;
        l.fill_opacity = f32::from(rec.fill_opacity()) / 255.0;
        l.clipped = rec.clipping != 0;
        let key = blend_override.unwrap_or(rec.blend_mode).key();
        l.blend = match BlendMode::from_psd_key(key) {
            Some(b) => b,
            None => {
                self.warn(format!("layer \"{}\": unknown blend mode {:?}; using Normal", l.name, String::from_utf8_lossy(&key)));
                BlendMode::Normal
            }
        };
        if let Some(Ok(BlockData::Protection(v))) = rec.block(b"lspf").and_then(TaggedBlock::parsed) {
            l.locks = blocks::locks_from_lspf(v);
        }
        // The record's transparency flag is set by a transparency lock or by Lock All (whose
        // `lspf` leaves the transparency bit clear): it adds a lock only where Lock All isn't on.
        if rec.flags.transparency_protected() && !l.locks.all {
            l.locks.transparency = true;
        }
        if let Some(Ok(BlockData::SheetColor(v))) = rec.block(b"lclr").and_then(TaggedBlock::parsed) {
            l.label = blocks::label_from_index(v);
        }
        // `lmfx` (multiple instances per kind) supersedes `lfx2` when present;
        // it stays in `psd_blocks`, `lfx2` in `Effects::psd_raw`.
        // Groups store their effects under `lfxs` (same layout as `lfx2`).
        let single = rec.block(b"lfx2").or_else(|| rec.block(b"lfxs"));
        if let Some(fx) = rec.block(b"lmfx").or(single) {
            let (enabled, items) = crate::effects_map::parse_lfx2(&fx.data).unwrap_or_else(|| (blocks::effects_enabled(&fx.data), Vec::new()));
            l.effects = Effects { enabled, items, psd_raw: single.map(|b| Arc::new(b.data.clone())), reference: None };
        } else if let Some(fx) = rec.block(b"lrFX")
            && !rec.section_type().is_folder()
            && let Some((enabled, items)) = crate::effects_map::parse_lrfx(&fx.data)
        {
            // Legacy effects only on non-group layers (Photoshop ignores
            // them on groups, see psd-tools effects/shape-fx.psd).
            l.effects = Effects { enabled, items, psd_raw: None, reference: None };
        }
        // Effects reference point (`fxrp`: two f64, x then y); also left in `psd_blocks`, where
        // export overwrites it from the field.
        if let Some(b) = rec.block(b"fxrp")
            && let (Some(x), Some(y)) = (b.data.get(..8), b.data.get(8..16))
        {
            let f = |s: &[u8]| f64::from_be_bytes(s.try_into().unwrap_or([0; 8]));
            l.effects.reference = Some((f(x), f(y)));
        }
        // Advanced Blending channel restrictions (`brst`: the u32 ids of channels left out);
        // also kept in `psd_blocks`, where export rewrites it from the field.
        if let Some(b) = rec.block(b"brst") {
            l.excluded_channels = crate::blocks::parse_brst(&b.data);
        }
        // Knockout (`knko`: none / shallow / deep); kept in `psd_blocks` too, rewritten from the
        // field on export.
        if let Some(v) = rec.block(b"knko").and_then(|b| b.data.first().copied()) {
            l.knockout = photosplice_doc::Knockout::from_psd(v);
        }
        // Blend Clipped Layers / Interior Effects as Group (`clbl`, `infx`), the same way.
        if let Some(v) = rec.block(b"clbl").and_then(|b| b.data.first().copied()) {
            l.blend_clipped = v != 0;
        }
        if let Some(v) = rec.block(b"infx").and_then(|b| b.data.first().copied()) {
            l.blend_interior = v != 0;
        }
        // Layer / Vector Mask Hides Effects (`lmgm`, `vmgm`; Photoshop writes them only when on).
        if let Some(v) = rec.block(b"lmgm").and_then(|b| b.data.first().copied()) {
            l.mask_hides_effects = v != 0;
        }
        if let Some(v) = rec.block(b"vmgm").and_then(|b| b.data.first().copied()) {
            l.vector_mask_hides_effects = v != 0;
        }
        // Transparency Shapes Layer (`tsly`; written only when off, or when the file had it).
        if let Some(v) = rec.block(b"tsly").and_then(|b| b.data.first().copied()) {
            l.transparency_shapes = v != 0;
        }
        // Blend If lives in the layer record's blending ranges.
        l.blend_if = crate::blocks::blend_if_from_ranges(&rec.blending_ranges);
        l.psd_id = rec.layer_id();
        // The layer's XMP packet (`shmd` › `cust` › `layerXMP`) becomes the field; the rest of
        // `shmd` stays in `psd_blocks`, where export puts the packet back.
        if let Some(i) = l.psd_blocks.iter().position(|(k, _)| k == b"shmd")
            && let Some((xmp, rest)) = l.psd_blocks.get(i).and_then(|(_, d)| photosplice_psd::metadata::take_layer_xmp(d))
        {
            l.xmp = Some(Arc::from(xmp));
            match rest {
                Some(data) => {
                    if let Some(b) = l.psd_blocks.get_mut(i) {
                        b.1 = Arc::new(data);
                    }
                }
                None => {
                    l.psd_blocks.remove(i);
                }
            }
        }
        let name = l.name.clone();
        l.mask = self.record_mask(rec, &name);
        // The mask's rectangle as Reference kept it (psd-tools posterize_16bits: the whole
        // canvas, black around a white column).
        if l.mask.is_some() {
            let r = match selected_real_mask(rec) {
                Some(real) => Some(real.rect),
                None => rec.layer_mask().map(|m| m.rect),
            };
            let held = l.mask.as_ref().map_or(Rect::EMPTY, |m| m.surface.content_bounds());
            l.psd_mask_rect = r.filter(|r| !r.is_empty()).map(|r| (Rect::new(r.left, r.top, r.right, r.bottom), held));
        }
    }

    fn layer_from_record(&mut self, rec: &LayerRecord) -> Layer {
        let name = rec.name();
        let fill_key = [b"SoCo", b"GdFl", b"PtFl"].into_iter().find(|k| rec.block(k).is_some());
        let vector_key = [b"vsms", b"vmsk"].into_iter().find(|k| rec.block(k).is_some());
        let adj_key = ADJUSTMENT_KEYS.into_iter().find(|k| rec.block(k).is_some());
        // `SoLE` (a linked smart object) before `PlLd`: a `PlLd` alone is CS2's record.
        let smart_key = [b"SoLd", b"SoLE", b"PlLd"].into_iter().find(|k| rec.block(k).is_some());
        let blocks = preserved_blocks(rec);
        // `psd_raw` shares the Arc of the matching `psd_blocks` entry.
        let principal = |k: &[u8; 4]| blocks.iter().find(|(bk, _)| bk == k).map(|(_, d)| d.clone());
        let mut fill_cache = None;

        let content = if let Some(k) = adj_key {
            let data = rec.block(k).map(|b| b.data.clone()).unwrap_or_default();
            let cged = rec.block(b"CgEd").map(|b| &b.data[..]);
            let adj = adjust_map::parse(
                k,
                &data,
                cged,
                match self.fmt.mode {
                    ColorMode::Rgb => adjust_map::Channels::Rgb,
                    ColorMode::Grayscale => adjust_map::Channels::Gray,
                    ColorMode::Cmyk => adjust_map::Channels::Cmyk,
                    ColorMode::Lab => adjust_map::Channels::Lab,
                    _ => adjust_map::Channels::Other,
                },
            );
            // Kept verbatim for saving, but it renders as nothing: say so rather than open the
            // layer silently without its effect (#1763).
            if matches!(adj, photosplice_doc::Adjustment::Unsupported { .. }) {
                // Reference 2026's Light adjustment shares the Brightness/Contrast key (#6542).
                let light = k == b"brit" && adjust_map::is_extended_brit(cged);
                let why = if light {
                    " (Light adjustments, with Exposure, Highlights, Shadows, Whites and Blacks, aren't supported yet)".to_string()
                } else {
                    adjust_map::unreadable_reason(k, &data).map(|r| format!(" ({r})")).unwrap_or_default()
                };
                self.warn(format!(
                    "layer \"{name}\": its {} settings could not be read{why}; the layer is kept as saved but has no effect",
                    if light { "Light" } else { adjust_map::label(k) }
                ));
            }
            LayerContent::Adjustment(adj)
        } else if rec.block(b"TySh").is_some() {
            // Typed model from TySh/EngineData (photosplice-text); Photoshop's pixels stay the cache.
            let data = rec.block(b"TySh").map(|b| b.data.clone()).unwrap_or_default();
            let mut t = photosplice_text::psd::text_layer_from_tysh(&data, self.dpi).unwrap_or_else(|| {
                let (text, transform) = blocks::parse_tysh(&data).unwrap_or_default();
                TextLayer { text, transform, ..Default::default() }
            });
            if let Some(txt2) = &self.txt2 {
                photosplice_text::psd::apply_txt2(&mut t, &data, txt2);
                photosplice_text::psd::apply_txt2_frame(&mut t, &data, txt2);
            }
            // The file's pixels are the cache only when it has some: ag-psd, GIMP and other
            // writers leave type layers without image data (Reference re-renders them on open),
            // and an empty cache showed nothing until the layer was edited; `text_import` renders
            // such a layer from its model. When the engine text itself is blank, Reference draws
            // nothing either: the empty pixels stay (storytold/photocraft@d2ad238e).
            let cache = self.record_surface(rec, &name);
            let drawn = !cache.content_bounds().is_empty() || photosplice_text::psd::engine_text_is_blank(&data);
            t.cache = drawn.then_some(cache);
            t.psd_raw = principal(b"TySh");
            LayerContent::Text(t)
        } else if let Some(k) = smart_key {
            let Placement { id, transform, perspective, warp } = match rec.block(k) {
                Some(b) if k == b"PlLd" => self.plld_placement(&b.data, &name),
                Some(b) => {
                    let (id, transform) = blocks::parse_smart(k, &b.data);
                    // Distort / Perspective: the fourth corner (the affine `transform` drops it).
                    let perspective = blocks::parse_smart_perspective(k, &b.data);
                    Placement { id, transform, perspective, warp: blocks::parse_placed_warp(k, &b.data) }
                }
                None => Placement::default(),
            };
            let contents_id =
                if id.is_empty() { SmartContentsId::fresh() } else { *self.smart_contents.entry(id.clone()).or_insert_with(SmartContentsId::fresh) };
            // Smart filters (`filterFX` in the placed-layer data) and their mask (`FEid`).
            let placed = rec.block(b"SoLd").or_else(|| rec.block(b"SoLE")).and_then(|b| crate::smart_map::parse_sold(&b.data));
            let stack = placed.as_ref().and_then(|p| p.stack.clone()).unwrap_or_default();
            let filter_mask = match &placed {
                Some(p) if !stack.filters.is_empty() => self.filter_mask(&p.placed, &stack, &name),
                _ => None,
            };
            // The stored pixels are the unmasked filter result: what shows is them mixed with the
            // unfiltered content (the `FEid` cache) by the filter mask.
            let mut cache = self.record_surface(rec, &name);
            if let (Some(m), Some(p)) = (filter_mask.as_ref().filter(|m| m.enabled), &placed)
                && let Some(u) = self.filter_effects.iter().find(|i| i.id == p.placed).and_then(|i| crate::smart_map::unfiltered_from_item(i, self.fmt))
            {
                cache = crate::smart_map::filter_mask_mix(&u, &cache, m);
            }
            let mut sm = SmartObject {
                contents_id,
                source: SmartSource::Linked { path: id },
                transform,
                smart_filters: stack.filters,
                cache: Some(cache),
                psd_raw: principal(k),
                filters_enabled: stack.enabled,
                filter_mask,
                warp,
                stack_mode: None,
                perspective,
            };
            crate::smart_map::pin_puppet_meshes(&mut sm);
            LayerContent::Smart(sm)
        } else if let Some((f, soft)) = soft_shape_fill(rec, vector_key.is_some(), fill_key) {
            // A shape whose vector mask has a density or feather is a fill layer seen through a
            // soft vector mask: the fill shows beyond the path, which the stored pixels (the
            // shape alone) lack. Import it as exactly that. A pattern fill keeps its stored
            // pixels as its rendering (a soft mask's pixels lack the fill beyond the path).
            if !soft && matches!(f, photosplice_doc::Fill::Pattern { .. }) && !rec.rect.is_empty() {
                fill_cache = Some(FillCache { fill: f.clone(), surface: self.record_surface(rec, &name) });
            }
            LayerContent::Fill(f)
        } else if (vector_key.is_some() && (fill_key.is_some() || rec.block(b"vstk").is_some())) || rec.block(b"vscg").is_some() {
            let fill = fill_key.and_then(|k| rec.block(k).and_then(|b| blocks::parse_fill(k, &b.data)));
            let mut sh = ShapeLayer { fill, cache: Some(self.record_surface(rec, &name)), psd_raw: vector_key.and_then(principal), ..Default::default() };
            let lookup = |k: &[u8; 4]| rec.block(k).map(|b| b.data.clone());
            crate::vector_map::shape_from_blocks(&mut sh, &lookup, self.file.header.width, self.file.header.height, self.dpi);
            (sh.density, sh.feather) = shape_mask_params(rec);
            // No stored pixels (32-bit documents, files saved without layer pixels): render the
            // shape from its path and fill, as Reference does when it opens the file. A soft
            // shape's stored pixels hold the shape alone, without the fill its density and feather
            // show beyond the path: render it too.
            let soft = sh.has_soft_mask() && sh.fill.is_some();
            if soft || ((rec.rect.is_empty() || rec.rect.size().is_err()) && (!sh.path.subpaths.is_empty() || sh.path.inverted)) {
                let canvas = Rect::new(0, 0, self.file.header.width as i32, self.file.header.height as i32);
                // Pattern paint tiles from the layer's effects reference point (`fxrp`).
                let reference = rec.block(b"fxrp").and_then(|b| {
                    let f = |s: &[u8]| Some(f64::from_be_bytes(s.try_into().ok()?));
                    Some((f(b.data.get(..8)?)?, f(b.data.get(8..16)?)?))
                });
                let patterns = photosplice_compose::shape_paint::ShapePatterns { patterns: &self.patterns, mode: self.fmt.mode, reference };
                sh.cache = Some(photosplice_compose::shape_paint::render_shape(&sh, self.fmt, canvas, patterns));
            }
            LayerContent::Shape(sh)
        } else if let Some(k) = fill_key {
            match rec.block(k).and_then(|b| blocks::parse_fill(k, &b.data)) {
                Some(f) => {
                    // Keep Photoshop's rendering of the fill so it composites exactly.
                    if !rec.rect.is_empty() {
                        fill_cache = Some(FillCache { fill: f.clone(), surface: self.record_surface(rec, &name) });
                    }
                    LayerContent::Fill(f)
                }
                None => {
                    self.warn(format!("layer \"{name}\": unreadable {} fill; imported as pixels", String::from_utf8_lossy(k)));
                    LayerContent::Raster(self.record_surface(rec, &name))
                }
            }
        } else if let Some(k) = unknown_adjustment_key(rec) {
            // An adjustment type no mapper knows: kept verbatim like an unreadable one, not
            // opened as an empty pixel layer without a word (storytold/photocraft#6575).
            let key = String::from_utf8_lossy(&k).into_owned();
            self.warn(format!(
                "layer \"{name}\": its adjustment settings could not be read (unknown adjustment type \"{key}\"); the layer is kept as saved but has no effect"
            ));
            let raw = rec.block(&k).map(|b| b.data.clone()).unwrap_or_default();
            LayerContent::Adjustment(photosplice_doc::Adjustment::Unsupported { psd_key: key, raw })
        } else {
            LayerContent::Raster(self.record_surface(rec, &name))
        };
        let rendered = matches!(content, LayerContent::Shape(_) | LayerContent::Text(_) | LayerContent::Smart(_));
        let raster = matches!(content, LayerContent::Raster(_));
        let mut l = Layer::new(name, content);
        l.psd_blocks = blocks;
        l.fill_cache = fill_cache;
        self.apply_common(&mut l, rec, None);
        // A pixel layer's rectangle as Reference kept it, transparent margin and all (psd-tools
        // 2layers: 8, 4 to 93, 50 around pixels from 43, 7).
        if raster && !rec.rect.is_empty() {
            let r = rec.rect;
            l.psd_rect = l.surface().map(|s| (Rect::new(r.left, r.top, r.right, r.bottom), s.content_bounds()));
        }
        // Mask flag bit 3: the user mask was rendered from vector data. For
        // shape/text/smart layers the cached pixels already include that
        // coverage, so applying it again would double-mask.
        if rendered && selected_real_mask(rec).is_none() && rec.layer_mask().is_some_and(|m| m.flags & 8 != 0) {
            l.mask = None;
        }
        if !matches!(l.content, LayerContent::Shape(_)) {
            self.apply_vector_mask(&mut l, rec);
        }
        // A pattern fill's stored pixels are the fill seen through its vector mask (Reference) or
        // the unclipped fill (our export). The compositor applies the vector mask itself, so take
        // the path's coverage back out of the stored alpha (psd-tools vector-mask2.psd: it was
        // applied twice, edges at the square of their coverage).
        if let (LayerContent::Fill(photosplice_doc::Fill::Pattern { .. }), Some(cache), Some(vm)) = (&l.content, l.fill_cache.as_mut(), &l.vector_mask) {
            vector_mask_alpha(&mut cache.surface, vm, true);
        }
        l
    }

    /// Typed vector mask from `vsms`/`vmsk` (non-shape layers). A user mask that Photoshop
    /// rendered from the vector data (flag bit 3, no separate real mask) is dropped: the
    /// compositor rasterizes the vector mask itself.
    fn apply_vector_mask(&mut self, l: &mut Layer, rec: &LayerRecord) {
        let Some(b) = rec.block(b"vsms").or_else(|| rec.block(b"vmsk")) else { return };
        let Some(mut vm) = crate::vector_map::vector_mask_from_block(&b.data, self.file.header.width, self.file.header.height) else { return };
        if let Some(m) = rec.layer_mask() {
            if let Some(p) = m.parameters {
                vm.density = p.vector_density.map_or(1.0, |d| f32::from(d) / 255.0);
                vm.feather = p.vector_feather.map_or(0.0, |f| f as f32);
            }
            if m.flags & 8 != 0 && selected_real_mask(rec).is_none() {
                l.mask = None;
            }
        }
        l.vector_mask = Some(vm);
    }

    fn build(&mut self, nodes: &[LayerNode], depth: usize) -> Vec<Layer> {
        let layers = self.file.layers();
        let ctl = self.ctl;
        nodes
            .iter()
            // A cancelled open stops decoding; the caller discards the partial document.
            .take_while(|_| !ctl.cancelled())
            .map(|n| match n {
                LayerNode::Layer { index } => {
                    let l = self.layer_from_record(&layers[*index]);
                    self.done += 1;
                    // Layers are 10–95 % of an open (the merged image and channels the rest).
                    self.ctl.progress(0.1 + 0.85 * self.done as f32 / self.total.max(1) as f32);
                    l
                }
                LayerNode::Group { index, children, divider } => {
                    let rec = &layers[*index];
                    let divider_blocks = divider.and_then(|d| layers.get(d)).map(divider_preserved).unwrap_or_default();
                    // The recursion here (and in every later consumer of the tree) is bounded by
                    // the document model's nesting cap; a deeper subtree is not imported.
                    let children = if depth >= photosplice_doc::MAX_GROUP_DEPTH {
                        self.warn(format!(
                            "group `{}` nests deeper than {} groups; its contents were not imported",
                            rec.name(),
                            photosplice_doc::MAX_GROUP_DEPTH
                        ));
                        Vec::new()
                    } else {
                        self.build(children, depth + 1)
                    };
                    let sd = rec.section_divider();
                    let expanded = sd.is_none_or(|s| s.kind != photosplice_psd::SectionType::ClosedFolder);
                    let artboard = crate::comps_map::ARTBOARD_KEYS.iter().find_map(|k| rec.block(k)).and_then(|b| crate::comps_map::parse_artboard(&b.data));
                    // A Reference Frame's stroke: `vstk` on the frame group, in a shape's layout.
                    let frame_stroke = rec.block(b"vstk").and_then(|b| crate::vector_map::parse_vstk(&b.data, self.dpi)).and_then(|v| v.stroke);
                    let mut l = Layer::new(rec.name(), LayerContent::Group(Group { children, expanded, artboard, divider_blocks, frame_stroke }));
                    l.psd_blocks = preserved_blocks(rec);
                    self.apply_common(&mut l, rec, sd.and_then(|s| s.blend_mode));
                    self.apply_vector_mask(&mut l, rec);
                    l
                }
            })
            .collect()
    }
}

/// Sets `Layer::link_group` from resource 1026's per-record ids (`nodes` and `layers` correspond).
fn apply_link_groups(nodes: &[LayerNode], layers: &mut [Layer], ids: &[u16]) {
    fn rec(nodes: &[LayerNode], layers: &mut [Layer], ids: &[u16], depth: usize) {
        for (n, l) in nodes.iter().zip(layers.iter_mut()) {
            let index = match n {
                LayerNode::Layer { index } => *index,
                LayerNode::Group { index, children, .. } => {
                    // Matches the importer's nesting cap: deeper children were not imported.
                    if depth < photosplice_doc::MAX_GROUP_DEPTH
                        && let LayerContent::Group(g) = &mut l.content
                    {
                        rec(children, &mut g.children, ids, depth + 1);
                    }
                    *index
                }
            };
            l.link_group = ids.get(index).copied().filter(|&g| g != 0).map(u64::from);
        }
    }
    rec(nodes, layers, ids, 0);
}

/// Rejects a file whose groups nest deeper than the document model's cap, with the actionable
/// limit error. Nesting past the cap could never be saved (.pcraft refuses it).
pub(crate) fn check_group_depth(file: &PsdFile) -> Result<(), crate::IoError> {
    if group_depth(file) > photosplice_doc::MAX_GROUP_DEPTH {
        return Err(crate::IoError::Unsupported(format!("layer groups nested deeper than {}", photosplice_doc::MAX_GROUP_DEPTH)));
    }
    Ok(())
}

/// Deepest group nesting of the file's layer records (a layer inside this many groups is the
/// deepest), computed like `layer_tree`'s stack — iteratively, so no file can make it recurse.
pub(crate) fn group_depth(file: &PsdFile) -> usize {
    use photosplice_psd::tagged::SectionType;
    let (mut open, mut depth) = (0usize, 0usize);
    for rec in file.layers() {
        match rec.section_type() {
            SectionType::BoundingDivider => {
                open += 1;
                depth = depth.max(open);
            }
            SectionType::OpenFolder | SectionType::ClosedFolder => open = open.saturating_sub(1),
            _ => {}
        }
    }
    depth
}

/// Whether `file` stores its spot planes the way earlier builds wrote them: straight (the maximum
/// = solid ink), the opposite of Reference, which stores 0 = solid ink in every PSD it saves
/// (storytold/photocraft@b92ac6fa, measured in Reference 27.11). Their files are recognised by
/// three things together:
///
/// - DisplayInfo (1077) marks at least one spot channel;
/// - the version info (1057) is byte for byte what those builds wrote: writer "Adobe Photoshop"
///   with reader "Adobe Photoshop CS6", both NUL-terminated (PhotoSplice 0.9.18, PhotoCraft
///   0.1.0 to 0.7.0), reader "Adobe Photoshop 2020" without a NUL (PhotoSplice since), or
///   "Adobe Photoshop 2026" without a NUL (PhotoCraft 0.8.2 to 0.11.1), either merged-data flag;
/// - there is no Alpha Identifiers resource (1053), or one numbered as those builds numbered a
///   new document's channels: the merged transparency's 0 first, then ids from 1 up to the
///   channel count. Reference numbers its channels from 3 up (27.11; its corpus files list 3, 2
///   or 6, 7, 8), and so does a save now. A Reference file that an earlier build opened and
///   saved kept Reference's 1053 and its planes as Reference stored them, so it is read in
///   Reference's polarity too.
///
/// Keeping these files' ink is the only reason this exists: deleting it (and its one caller)
/// reads every file in Reference's polarity, at the cost of inverting the spot ink of PSDs saved
/// by those builds.
pub(crate) fn earlier_spot_planes(file: &PsdFile) -> bool {
    use photosplice_psd::descriptor::UnicodeString;
    use photosplice_psd::resources::VersionInfo;

    let marks_spot = file.resource(crate::channel_map::DISPLAY_INFO).is_some_and(|r| crate::channel_map::display_info_marks_spot(&r.data));
    if !marks_spot {
        return false;
    }
    if let Some(r) = file.resource(ids::ALPHA_IDS) {
        let ids: Vec<u32> = r.data.chunks_exact(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
        let user = ids.strip_prefix(&[0]).unwrap_or(&ids);
        let mut seen = std::collections::HashSet::new();
        let ours = r.data.len() % 4 == 0 && user.iter().all(|&i| i >= 1 && usize::try_from(i).is_ok_and(|i| i <= user.len()) && seen.insert(i));
        if !ours {
            return false;
        }
    }
    let Some(r) = file.resource(ids::VERSION_INFO) else { return false };
    // Byte for byte: a resource with anything after the fields is someone else's.
    let Ok(v) = VersionInfo::from_bytes(&r.data) else { return false };
    if v.to_bytes() != r.data {
        return false;
    }
    let writers = [
        (UnicodeString::new_nul("Adobe Photoshop"), UnicodeString::new_nul("Adobe Photoshop CS6")),
        (UnicodeString::new("Adobe Photoshop"), UnicodeString::new("Adobe Photoshop 2020")),
        (UnicodeString::new("Adobe Photoshop"), UnicodeString::new("Adobe Photoshop 2026")),
    ];
    v.version == 1 && v.file_version == 1 && writers.iter().any(|(writer, reader)| v.writer == *writer && v.reader == *reader)
}

/// Additional-layer-information keys (Adobe PSD spec, plus `cust`, `vowv` and `SoLE` seen in
/// Reference's files) that are not an adjustment of their own: names, ids, locks, effects,
/// masks, metadata, and the fill, type, placed and shape content read before.
const LAYER_INFO_KEYS: [&[u8; 4]; 50] = [
    b"luni", b"lyid", b"lnsr", b"lsct", b"lsdk", b"lspf", b"lclr", b"iOpa", b"clbl", b"infx", b"knko", b"tsly", b"lmgm", b"vmgm", b"brst", b"shmd", b"fxrp",
    b"lfx2", b"lfxs", b"lmfx", b"lrFX", b"lyvr", b"sn2P", b"cust", b"CgEd", b"vmsk", b"vsms", b"vogk", b"vowv", b"vstk", b"vscg", b"artb", b"artd", b"abdd",
    b"FMsk", b"PxSc", b"PxSD", b"cinf", b"ffxi", b"shpa", b"anFX", b"SoCo", b"GdFl", b"PtFl", b"TySh", b"tySh", b"SoLd", b"SoLE", b"PlLd", b"plLd",
];

/// The key of an adjustment layer whose type no mapper knows (storytold/photocraft#6575), e.g.
/// Reference 4's `hue ` or a type newer than PhotoSplice. Reference writes every adjustment
/// layer without pixels and with "pixel data irrelevant" set (every one in the corpus; pixel,
/// type and smart layers never have it). Such a record that is not a group and carries exactly
/// one block that is neither a known layer-information key nor a known adjustment is that
/// adjustment. More than one candidate is a guess, so the layer stays an (empty) pixel layer;
/// either way no pixels can be lost and the block is saved back verbatim.
fn unknown_adjustment_key(rec: &LayerRecord) -> Option<[u8; 4]> {
    let marked = rec.flags.bit4_useful() && rec.flags.pixel_data_irrelevant();
    if !marked || !rec.rect.is_empty() || rec.block(b"lsct").is_some() || rec.block(b"lsdk").is_some() {
        return None;
    }
    let mut unknown = rec.blocks.iter().filter(|b| !LAYER_INFO_KEYS.contains(&&b.key) && !ADJUSTMENT_KEYS.contains(&&b.key));
    let only = unknown.next()?;
    // A key that isn't four printable ASCII bytes names no adjustment (nor saves back as one).
    (unknown.next().is_none() && only.key.iter().all(|c| c.is_ascii_graphic() || *c == b' ')).then_some(only.key)
}

fn preserved_blocks(rec: &LayerRecord) -> Vec<([u8; 4], Arc<Vec<u8>>)> {
    rec.blocks.iter().filter(|b| !REGENERATED.contains(&&b.key)).map(|b| (b.key, Arc::new(b.data.clone()))).collect()
}

/// A group's end divider's blocks, its layer id (`lyid`) included: export reuses it.
fn divider_preserved(rec: &LayerRecord) -> Vec<([u8; 4], Arc<Vec<u8>>)> {
    rec.blocks.iter().filter(|b| &b.key == b"lyid" || !REGENERATED.contains(&&b.key)).map(|b| (b.key, Arc::new(b.data.clone()))).collect()
}

/// Plane `i` of a decoded merged image whose planes are `plane` bytes each, or `None` when it is
/// short or the offsets overflow.
fn merged_plane(all: &[u8], i: usize, plane: usize) -> Option<&[u8]> {
    all.get(i.checked_mul(plane)?..i.checked_add(1)?.checked_mul(plane)?)
}

/// The merged image of a file the layered path does not open (Bitmap, Indexed, Duotone; 1-bit
/// files) as RGBA8. What `composite_rgba8` can't read (Multichannel) shows its first channels as
/// RGB. An output over `cap` bytes is refused, never allocated (#5200).
fn flat_composite(
    file: &PsdFile,
    merged: Option<&Result<Vec<u8>, photosplice_psd::PsdError>>,
    cap: u64,
) -> Result<photosplice_psd::RgbaImage, photosplice_psd::PsdError> {
    use photosplice_psd::PsdError;
    match file.composite_rgba8() {
        Ok(img) => return Ok(img),
        // Over the output budget: the fallback below would make the same allocation.
        Err(e @ PsdError::LimitExceeded(_)) => return Err(e),
        Err(_) => {}
    }
    let all = match merged {
        Some(Ok(all)) => all,
        Some(Err(e)) => return Err(e.clone()),
        None => return Err(PsdError::Invalid("no merged image".into())),
    };
    let h = &file.header;
    let (w, hh) = (h.width as usize, h.height as usize);
    let len = w
        .checked_mul(hh)
        .and_then(|n| n.checked_mul(4))
        .filter(|&len| len as u64 <= cap)
        .ok_or(PsdError::LimitExceeded("RGBA output exceeds MAX_DECODED_BYTES"))?;
    let plane = h.row_bytes().checked_mul(hh).ok_or(PsdError::LimitExceeded("plane size overflow"))?;
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| PsdError::LimitExceeded("not enough memory for RGBA output"))?;
    data.resize(len, 255u8);
    for c in 0..3.min(usize::from(h.channels)) {
        let bytes = merged_plane(all, c, plane).ok_or_else(|| PsdError::Invalid("channel size mismatch".into()))?;
        let p = photosplice_psd::pixels::plane_to_u8(bytes, h.depth, w, hh)?;
        for (px, v) in data.as_chunks_mut::<4>().0.iter_mut().zip(&p) {
            px[c] = *v;
        }
    }
    Ok(photosplice_psd::RgbaImage { left: 0, top: 0, width: h.width, height: h.height, data })
}

/// Writes RGBA8 `data` covering `canvas` into `s`, a band of tile rows at a time (no full-size
/// float copy of the image).
fn write_rgba8(s: &mut Surface, canvas: Rect, data: &[u8]) {
    let fmt = s.format();
    let row = (canvas.width() as usize).saturating_mul(4);
    let mut vals = Vec::new();
    let mut y = canvas.y0;
    while y < canvas.y1 {
        let band = Rect::new(canvas.x0, y, canvas.x1, y.saturating_add(TILE_SIZE).min(canvas.y1));
        let start = ((y - canvas.y0) as usize).saturating_mul(row);
        let Some(rows) = data.get(start..start.saturating_add((band.height() as usize).saturating_mul(row))) else { break };
        vals.clear();
        for p in rows.as_chunks::<4>().0 {
            vals.extend(photosplice_raster::from_rgba(&fmt, p.map(|x| f32::from(x) / 255.0)));
        }
        s.write_region(band, &vals);
        y = band.y1;
    }
}

pub(crate) fn parse_guides(data: &[u8], doc: &mut Document) {
    let rd = |at: usize| data.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let Some(count) = rd(12) else { return };
    for i in 0..count as usize {
        let at = 16 + i * 5;
        let (Some(loc), Some(&dir)) = (rd(at), data.get(at + 4)) else { break };
        let pos = f64::from(loc as i32) / 32.0;
        if dir == 1 {
            doc.guides.horizontal.push(pos);
        } else {
            doc.guides.vertical.push(pos);
        }
    }
}

/// A flattened file's merged image as its layer: like Reference, an opaque one is the locked
/// Background (Reference 27.11 opens psd-tools' flat Bitmap and Indexed files that way), so it is
/// written back as one (storytold/photocraft@57624bd0).
fn flat_background(s: Surface) -> Layer {
    // A band of tile rows at a time (no full-size float copy), stopping at the first
    // transparent pixel.
    let opaque = {
        let r = s.content_bounds();
        let n = s.channels();
        let mut vals = Vec::new();
        let mut y = r.y0;
        let mut opaque = !r.is_empty();
        while opaque && y < r.y1 {
            let band = Rect::new(r.x0, y, r.x1, y.saturating_add(TILE_SIZE).min(r.y1));
            s.read_region_into(band, &mut vals);
            opaque = vals.chunks_exact(n).all(|p| p.last().is_some_and(|a| *a >= 1.0));
            y = band.y1;
        }
        opaque
    };
    let mut l = Layer::new("Background", LayerContent::Raster(s));
    l.locks.transparency = opaque;
    l.locks.position = opaque;
    l
}

/// Reference opens a file's bottom layer as its Background when that layer's record has no
/// transparency (`-1`) channel, whatever its name and lock flags say: it is then locked
/// (measured upstream on Reference 27.11 with psd-tools and ag-psd files whose bottom layer is
/// called "Фон", "bg" or "Layer 1" and carries no locks; storytold/photocraft@57624bd0).
fn mark_background(file: &PsdFile, layers: &mut [Layer]) {
    let Some(rec) = file.layers().first() else { return };
    let Some(bottom) = layers.first_mut() else { return };
    let opaque_record = !rec.channels.is_empty() && rec.channels.iter().all(|c| c.id >= 0);
    if opaque_record && matches!(bottom.content, LayerContent::Raster(_)) && !bottom.clipped {
        bottom.locks.transparency = true;
        bottom.locks.position = true;
    }
}

/// The layers `file` had selected, its target first: the ids of resource 1069 (a u16 count,
/// then u32 layer ids) and the record of resource 1024 (a u16 record index), found in `doc` by
/// their PSD layer ids. Empty when the file names none of `doc`'s layers.
pub(crate) fn selection(file: &PsdFile, doc: &Document) -> Vec<photosplice_doc::LayerId> {
    let by_psd: std::collections::HashMap<u32, photosplice_doc::LayerId> = doc.walk().into_iter().filter_map(|(_, _, l)| Some((l.psd_id?, l.id))).collect();
    let target = file
        .resource(ids::LAYER_STATE)
        .and_then(|r| r.data.get(..2))
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        .and_then(|i| file.layers().get(i))
        .and_then(LayerRecord::layer_id)
        .and_then(|id| by_psd.get(&id).copied());
    let listed: Vec<photosplice_doc::LayerId> = file
        .resource(ids::LAYER_SELECTION_IDS)
        .map(|r| {
            let n = r.data.get(..2).map_or(0, |b| usize::from(u16::from_be_bytes([b[0], b[1]])));
            (0..n).filter_map(|k| r.data.get(2 + k * 4..6 + k * 4)).filter_map(|b| by_psd.get(&u32::from_be_bytes([b[0], b[1], b[2], b[3]])).copied()).collect()
        })
        .unwrap_or_default();
    let mut out: Vec<photosplice_doc::LayerId> = target.into_iter().collect();
    out.extend(listed.into_iter().filter(|id| Some(*id) != target));
    out
}

/// Converts a parsed PSD into a document. Never fails: problems become warnings.
pub fn psd_to_document(file: &PsdFile) -> (Document, Vec<String>) {
    // Never cancelled, so always `Some`; the fallback is unreachable.
    psd_to_document_with(file, &photosplice_raster::Interrupt::NONE)
        .unwrap_or_else(|| (Document::new("Untitled", Size::new(1, 1), ColorMode::Rgb, SampleType::U8), Vec::new()))
}

/// [`psd_to_document`] for a background open: checks `ctl` per layer record and reports
/// progress. `None` when cancelled.
pub fn psd_to_document_with(file: &PsdFile, ctl: &photosplice_raster::Interrupt) -> Option<(Document, Vec<String>)> {
    psd_to_document_decoded(file, ctl, None)
}

/// Whether the import reads the merged composite: for a flattened or multichannel file (it *is*
/// the image), a file without layers, or extra alpha/spot channels behind the colour ones.
pub(crate) fn merged_needed(file: &PsdFile) -> bool {
    let h = &file.header;
    let mode = doc_mode(h.color_mode).unwrap_or(ColorMode::Rgb);
    // A layered mode is its own pixel format, so these are the document's colour channels
    // (Duotone layers are stored like grayscale ones, see `psd_to_document_decoded`).
    let layered = matches!(mode, ColorMode::Grayscale | ColorMode::Rgb | ColorMode::Cmyk | ColorMode::Lab | ColorMode::Duotone) && h.depth != 1;
    !layered || file.layers().is_empty() || usize::from(h.channels) > mode.color_channels() + usize::from(file.merged_has_alpha())
}

/// A damaged merged preview need not prevent opening independently stored layers (#6152).
/// Other modes are imported flattened, so their merged image cannot be discarded.
pub(crate) fn can_recover_layers(file: &PsdFile) -> bool {
    matches!(file.header.color_mode, PsdMode::Grayscale | PsdMode::Rgb | PsdMode::Cmyk | PsdMode::Lab | PsdMode::Duotone)
        && file.header.depth != 1
        && !file.layers().is_empty()
}

/// [`psd_to_document_with`] with the merged image already decoded (by
/// [`PsdFile::from_bytes_and_merged`] with [`merged_needed`]), so it is not decoded again.
pub(crate) fn psd_to_document_decoded(
    file: &PsdFile,
    ctl: &photosplice_raster::Interrupt,
    decoded: Option<photosplice_psd::Result<Vec<u8>>>,
) -> Option<(Document, Vec<String>)> {
    psd_to_document_decoded_integrity(file, ctl, decoded).map(|(document, warnings, _)| (document, warnings))
}

/// [`psd_to_document_decoded`], also reporting whether channel, layer or merged-image data that
/// could not be read was discarded: such a document must not be saved over its source.
pub(crate) fn psd_to_document_decoded_integrity(
    file: &PsdFile,
    ctl: &photosplice_raster::Interrupt,
    decoded: Option<photosplice_psd::Result<Vec<u8>>>,
) -> Option<(Document, Vec<String>, bool)> {
    let h = &file.header;
    let mut warnings = Vec::new();
    let mode = doc_mode(h.color_mode).unwrap_or_else(|| {
        warnings.push(format!("unknown color mode {}; importing as RGB", h.color_mode.as_u16()));
        ColorMode::Rgb
    });
    // Duotone layers are stored like grayscale ones (the gray plate plus transparency).
    let layered = matches!(mode, ColorMode::Grayscale | ColorMode::Rgb | ColorMode::Cmyk | ColorMode::Lab | ColorMode::Duotone) && h.depth != 1;
    let multichannel = mode == ColorMode::Multichannel && h.depth != 1;
    let depth = if layered || multichannel { sample_for_depth(h.depth) } else { SampleType::U8 };
    let mut doc = Document::new("Untitled", Size::new(h.width, h.height), mode, depth);

    // Resources.
    for r in &file.resources {
        match r.id {
            ids::RESOLUTION_INFO => {
                if let Ok(ri) = photosplice_psd::ResolutionInfo::from_bytes(&r.data) {
                    // Fixed 16.16 hRes/vRes are pixels per inch whatever the display unit; the
                    // unit shorts only say how to show that number (1 = px/in, 2 = px/cm).
                    let (x, y) = (ri.h_res(), ri.v_res());
                    doc.resolution_dpi = x as f32;
                    warnings.extend(crate::unequal_resolution_warning(x, y));
                    // Kept for its display units (pixels/cm, width in cm…) when export wouldn't
                    // write it the same, see `resolution_resource`.
                    if r.data != photosplice_psd::ResolutionInfo::from_dpi(f64::from(doc.resolution_dpi)).to_bytes() {
                        doc.metadata.psd_resources.push((r.id, photosplice_psd::resources::decode_resource_name(&r.name), Arc::new(r.data.clone())));
                    }
                }
            }
            ids::ICC_PROFILE => doc.icc_profile = Some(Arc::new(r.data.clone())),
            ids::XMP => doc.metadata.xmp = Some(String::from_utf8_lossy(&r.data).into_owned()),
            ids::EXIF => doc.metadata.exif = Some(Arc::new(r.data.clone())),
            1032 => parse_guides(&r.data, &mut doc),
            ids::GLOBAL_ANGLE | ids::GLOBAL_ALTITUDE => {
                if let Some(b) = r.data.get(..4) {
                    let v = i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32;
                    if r.id == ids::GLOBAL_ANGLE {
                        doc.global_light.angle = v;
                    } else {
                        doc.global_light.altitude = v;
                    }
                }
            }
            id if crate::vector_map::SAVED_PATHS.contains(&id) => match crate::vector_map::path_from_resource(&r.data, h.width, h.height) {
                Some(path) => doc.paths.push(photosplice_doc::NamedPath {
                    name: String::from_utf8_lossy(&r.name).into_owned(),
                    path,
                    psd_raw: Some(Arc::new(r.data.clone())),
                }),
                None => doc.metadata.psd_resources.push((id, photosplice_psd::resources::decode_resource_name(&r.name), Arc::new(r.data.clone()))),
            },
            crate::vector_map::WORK_PATH => {
                doc.work_path = crate::vector_map::path_from_resource(&r.data, h.width, h.height);
            }
            crate::vector_map::CLIPPING_PATH => {
                // Kept raw (layout beyond the name is not modelled); the name is exposed.
                let n = usize::from(r.data.first().copied().unwrap_or(0));
                let name = r.data.get(1..1 + n).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
                doc.clipping_path = Some(photosplice_doc::ClippingPath { name, flatness: 0.0 });
                doc.metadata.psd_resources.push((r.id, photosplice_psd::resources::decode_resource_name(&r.name), Arc::new(r.data.clone())));
            }
            id if MAPPED_RESOURCES.contains(&id) => {}
            // The older DisplayInfo is regenerated from the channels on export; kept only as the
            // note that the file had it.
            crate::channel_map::DISPLAY_INFO_OLD => doc.metadata.psd_resources.push((r.id, String::new(), Arc::new(Vec::new()))),
            // The layer id seed: export writes the highest layer id, never less than this, so it
            // is kept only when it says more than the ids do.
            ids::DOCUMENT_IDS_SEED
                if r.data.get(..4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    <= file.layers().iter().filter_map(LayerRecord::layer_id).max().unwrap_or(0) => {}
            // Alpha ids: kept only when they aren't the ones export writes by default anyway
            // (transparency 0, then 1, 2…), so the document model stays canonical.
            ids::ALPHA_IDS
                if r.data
                    == crate::psd_export::alpha_ids_resource(
                        None,
                        file.merged_has_alpha(),
                        file.resource(ids::UNICODE_ALPHA_NAMES).map_or(0, |n| photosplice_psd::resources::unicode_names(&n.data).len()),
                    ) => {}
            id => doc.metadata.psd_resources.push((id, photosplice_psd::resources::decode_resource_name(&r.name), Arc::new(r.data.clone()))),
        }
    }
    crate::guides_map::apply_colors(&mut doc);
    for b in &file.global_blocks {
        doc.metadata.psd_global_blocks.push((b.signature, b.key, Arc::new(b.data.clone())));
    }
    // The global layer mask info (default overlay colour and opacity for new masks), kept for
    // export under a key no tagged block uses, when it isn't what export writes anyway.
    // (A TIFF's `LMsk` comes back as the writer's 14-byte default when ours was empty.)
    if let Some(m) = file.global_layer_mask.as_ref().filter(|m| !m.data.is_empty() && m.data != photosplice_psd::tiff::DEFAULT_GLOBAL_MASK) {
        doc.metadata.psd_global_blocks.push((*b"\0\0\0\0", crate::psd_export::GLOBAL_MASK_KEY, Arc::new(m.data.clone())));
    }
    // A 16/32-bit file whose layer block can't be parsed would otherwise open as a flattened
    // file without a word (#2700). The raw block is kept, but a PSD save writes the document's
    // own layers in its place (see `psd_export`).
    let unsafe_for_editing = file.unreadable_layer_block().is_some();
    if let Some((b, e)) = file.unreadable_layer_block() {
        warnings.push(format!(
            "the layers ({} block) could not be read ({e}); only the merged image was opened. Saving as PSD replaces the unreadable layer data",
            b.key_str()
        ));
    }
    doc.patterns = crate::pattern_map::from_global_blocks(&doc);
    // Notes (`Anno`) and the measurement scale (resource 1074); raw data stays for verbatim export.
    doc.notes = crate::annotations_map::notes_from_blocks(&doc);
    let anno_warning = crate::annotations_map::anno_unreadable(&doc)
        .then(|| "the notes (Anno block) could not be read; they are kept unchanged on PSD save unless a note is added".to_string());
    if let Some(scale) = crate::annotations_map::raw_scale(&doc) {
        doc.measurement.scale = scale;
    }

    let fmt = doc.pixel_format();
    let cc = fmt.mode.color_channels();
    let mut cx = Ctx {
        file,
        fmt,
        mask_fmt: PixelFormat::new(ColorMode::Grayscale, depth, false),
        cc,
        cmyk: fmt.mode == ColorMode::Cmyk,
        warnings,
        unsafe_for_editing,
        dpi: doc.resolution_dpi,
        txt2: file.global_blocks.iter().find(|b| &b.key == b"Txt2").and_then(|b| photosplice_text::psd::parse_txt2(&b.data)),
        filter_effects: Vec::new(),
        smart_contents: Default::default(),
        plld_sizes: Default::default(),
        ctl: *ctl,
        done: 0,
        total: file.layers().len(),
        patterns: doc.patterns.clone(),
    };
    if let Some(w) = anno_warning {
        cx.warn(w);
    }
    for b in file.global_blocks.iter().filter(|b| matches!(&b.key, b"FEid" | b"FXid")) {
        // Smart-filter caches can be large: a cancelled open stops between blocks.
        if ctl.cancelled() {
            return None;
        }
        match photosplice_psd::filter_effects::FilterEffects::parse(&b.data) {
            Ok(fx) => cx.filter_effects.extend(fx.items),
            Err(e) => cx.warn(format!("smart filter masks ({}) could not be read: {e}", b.key_str())),
        }
    }
    if ctl.cancelled() {
        return None;
    }

    let (w, hh) = (h.width as usize, h.height as usize);
    // Pixels per plane and bytes per merged plane, checked: a 1-bit plane can decode within the
    // budget while `w * hh` does not fit a 32-bit `usize` (wasm32).
    let sizes = w.checked_mul(hh).zip(h.row_bytes().checked_mul(hh));
    let canvas = Rect::new(0, 0, h.width as i32, h.height as i32);
    // The merged composite is decoded only when something consumes it: a flattened or
    // multichannel file (it *is* the image), or extra alpha/spot channels behind the colour
    // ones. A normal layered Photoshop save carries a merged composite nobody reads - roughly
    // half the file's bytes, decoded and thrown away on every open before this.
    let merged = if merged_needed(file) {
        let m = decoded.unwrap_or_else(|| file.decode_merged());
        if ctl.cancelled() {
            return None;
        }
        ctl.progress(0.1);
        if let Err(e) = &m {
            cx.warn_unreadable_data(format!("merged image could not be decoded: {e}"));
            if can_recover_layers(file) {
                cx.warn_unreadable_data("extra alpha/spot channels in the merged image could not be recovered");
            }
        }
        Some(m)
    } else {
        if let Some(Err(e)) = decoded {
            cx.warn(format!("merged image could not be decoded; opened the available layers instead: {e}"));
        }
        None
    };

    if h.color_mode == PsdMode::Duotone && !file.color_mode_data.is_empty() {
        // The inks (`duotone_map`); the block is also kept raw, written back while they stay
        // unedited. An ink whose colour is unknown (a colour book without its Lab equivalent)
        // would show black and darken the image: the gray plate is shown instead.
        let mut unknown = false;
        let alternate = file.resource(crate::duotone_map::ALTERNATE_DUOTONE_COLORS).map(|r| r.data.as_slice());
        let inks = crate::duotone_map::parse(&file.color_mode_data, alternate, &mut unknown).filter(|_| !unknown);
        if inks.is_none() {
            cx.warn("duotone inks are not interpreted (shown as grayscale)");
        }
        let inks = inks.unwrap_or_else(|| vec![photosplice_doc::DuotoneInk::new("Black", [0.0; 3])]);
        doc.duotone = Some(photosplice_doc::Duotone { inks, psd_raw: Some(file.color_mode_data.clone()) });
    }
    if multichannel {
        // Ink channels only (no layers); see `multichannel_map`.
        if let Some(Ok(all)) = &merged {
            let names = file.resource(1045).map(|r| photosplice_psd::resources::unicode_names(&r.data)).unwrap_or_default();
            crate::multichannel_map::import(file, all, &mut doc, &names, &mut cx.warnings);
        }
        if !file.layers().is_empty() {
            cx.warn(format!("Multichannel documents have no layers: {} layer records were not imported", file.layers().len()));
        }
    } else if layered {
        // Capped like `build` (#2940): a group past the document's nesting cap keeps no children,
        // so no file can make this tree, or anything walking or dropping it, recurse deeper.
        let tree = file.layer_tree_max_depth(photosplice_doc::MAX_GROUP_DEPTH);
        // Colours stored in the document's CMYK space (Gradient Map stops…) convert through
        // its own profile, as the compositor and the PSD writer read them.
        let space = photosplice_compose::cmyk_space(&doc);
        doc.layers = photosplice_color::convert::with_cmyk_space(space.as_ref(), || cx.build(&tree, 0));
        // The reference's Background: the bottom record stored without a transparency channel (-1),
        // locked whatever its (localized) name and whether or not the file carries an `lspf`
        // block. Its name is kept.
        mark_background(file, &mut doc.layers);
        // Layer › Link Layers: resource 1026 holds one group id per layer record (0 = unlinked).
        if let Some(Ok(photosplice_psd::resources::ResourceData::LayerGroupInfo(groups))) =
            file.resources.iter().find(|r| r.id == ids::LAYER_GROUP_INFO).and_then(photosplice_psd::resources::ImageResource::parsed)
        {
            apply_link_groups(&tree, &mut doc.layers, &groups);
        }
        if doc.layers.is_empty()
            && let Some(Ok(all)) = &merged
            // Always `Some` here: a decoded 8/16/32-bit plane holds at least `w * hh` bytes.
            && let Some((n, plane)) = sizes
        {
            // Flattened file: the merged image becomes the background layer.
            let alpha_idx = if file.merged_has_alpha() { Some(cc) } else { None };
            let mut planes: Vec<Option<&[u8]>> = (0..cc).map(|c| merged_plane(all, c, plane)).collect();
            planes.push(alpha_idx.and_then(|a| merged_plane(all, a, plane)));
            let mut fill = vec![zero_sample(depth); cc];
            fill.push(max_sample(depth));
            let mut inv = vec![cx.cmyk; cc];
            inv.push(false);
            let mut bytes = interleave(&planes, &fill, n, depth, &inv);
            if fmt.mode == ColorMode::Lab && depth == SampleType::U16 {
                crate::pixels::lab16_chroma(&mut bytes, cc + 1, true);
            }
            let mut s = Surface::from_interleaved(fmt, canvas, &bytes);
            if alpha_idx.is_some() {
                // Undo Photoshop's white matting of the merged image.
                // A band of tile rows at a time (no full-size float copy of the image).
                let white = photosplice_raster::from_rgba(&fmt, [1.0, 1.0, 1.0, 1.0]);
                let mut vals = Vec::new();
                let mut y = canvas.y0;
                while y < canvas.y1 {
                    let band = Rect::new(canvas.x0, y, canvas.x1, y.saturating_add(TILE_SIZE).min(canvas.y1));
                    s.read_region_into(band, &mut vals);
                    for px in vals.chunks_exact_mut(cc + 1) {
                        let a = px[cc];
                        for c in 0..cc {
                            px[c] = if a <= 0.0 { 0.0 } else { crate::pixels::unmatte(px[c], a, white[c]) };
                        }
                    }
                    s.write_region(band, &vals);
                    y = band.y1;
                }
            }
            s.prune();
            let mut bg = Layer::new("Background", LayerContent::Raster(s));
            if alpha_idx.is_none() {
                bg.locks.transparency = true;
                bg.locks.position = true;
            }
            doc.layers.push(bg);
            doc.metadata.psd_flat = true;
        }
    } else {
        if !file.layers().is_empty() {
            cx.warn(format!("{:?} documents are imported flattened: {} layer records were not imported", h.color_mode, file.layers().len()));
        } else {
            cx.warn(format!("{:?} {}-bit document converted to {:?} 8-bit for editing", h.color_mode, h.depth, fmt.mode));
        }
        if h.color_mode == PsdMode::Indexed && file.color_mode_data.len() >= 768 {
            // Planar palette: 256 reds, 256 greens, 256 blues (the Color Table).
            let m = &file.color_mode_data;
            let u16_of = |id: u16| file.resource(id).and_then(|r| r.data.get(..2)).map(|b| u16::from_be_bytes([b[0], b[1]]));
            // Resource 1046: how many entries are used (the rest of the 256 are padding).
            let count = u16_of(crate::flat_modes::COLOR_COUNT).map_or(256, |n| usize::from(n).clamp(1, 256));
            let colors = (0..count).map(|i| [m[i], m[256 + i], m[512 + i]]).collect();
            let transparent = u16_of(crate::flat_modes::TRANSPARENCY_INDEX).filter(|&t| usize::from(t) < count).map(|t| t as u8);
            doc.color_table = Some(photosplice_doc::ColorTable { colors, transparent });
        } else if h.color_mode == PsdMode::Duotone {
            // Kept with the document (see below).
        } else if !file.color_mode_data.is_empty() {
            cx.warn("color mode data is not preserved");
        }
        match flat_composite(file, merged.as_ref(), photosplice_psd::compression::MAX_DECODED_BYTES) {
            Ok(mut img) => {
                // Indexed Color › Transparency: pixels of that palette entry are transparent.
                if let Some(t) = doc.color_table.as_ref().and_then(|c| c.transparent)
                    && h.color_mode == PsdMode::Indexed
                    && let Some(Ok(plane)) = &merged
                {
                    for (px, idx) in img.data.chunks_exact_mut(4).zip(plane.iter()) {
                        if *idx == t {
                            px[3] = 0;
                        }
                    }
                }
                let mut s = Surface::new(fmt);
                write_rgba8(&mut s, canvas, &img.data);
                drop(img);
                s.prune();
                doc.layers.push(flat_background(s));
                doc.metadata.psd_flat = true;
            }
            // A merged image that failed to decode was reported above.
            Err(_) if matches!(merged, Some(Err(_))) => {}
            Err(e) => cx.warn_unreadable_data(format!("the image could not be read: {e}")),
        }
    }

    // Extra (alpha / spot) channels of the merged image.
    if layered
        && let Some(Ok(all)) = &merged
        && let Some((n, plane)) = sizes
    {
        let first = cc + usize::from(file.merged_has_alpha());
        let names = file.resource(1045).map(|r| photosplice_psd::resources::unicode_names(&r.data)).unwrap_or_default();
        // Photoshop lists the merged transparency first ("Transparency") in the channel names and
        // display info, the alpha channels after it: a first name "Transparency", or one name
        // per extra channel, the merged transparency included.
        let skip = usize::from(
            file.merged_has_alpha()
                && (names.first().is_some_and(|n| n == photosplice_psd::resources::TRANSPARENCY_NAME)
                    || names.len() == usize::from(h.channels).saturating_sub(cc)),
        );
        let names = names.get(skip..).unwrap_or_default();
        // Which planes hold spot ink in Reference's polarity (0 = solid ink): the DisplayInfo
        // records the channel options are read from below, the transparency's first when `skip`
        // is 1. A file from an earlier build stores them straight and is read as it was written.
        let legacy = earlier_spot_planes(file);
        let reference_spots = if legacy {
            Vec::new()
        } else if let Some(r) = file.resource(crate::channel_map::DISPLAY_INFO) {
            crate::channel_map::spot_flags(&r.data, true, skip)
        } else if let Some(r) = file.resource(crate::channel_map::DISPLAY_INFO_OLD) {
            crate::channel_map::spot_flags(&r.data, false, skip)
        } else {
            Vec::new()
        };
        if legacy {
            // Its 1053 numbers the channels as those builds did, which is how the file was told
            // apart: a save numbers them afresh, so the file it writes is read in Reference's
            // polarity.
            doc.metadata.psd_resources.retain(|(id, ..)| *id != ids::ALPHA_IDS);
        }
        for (k, idx) in (first..usize::from(h.channels)).enumerate() {
            let Some(p) = merged_plane(all, idx, plane) else { break };
            let mut s = Surface::new(cx.mask_fmt);
            let spot = reference_spots.get(k).copied().unwrap_or(false);
            s.write_interleaved(canvas, &interleave(&[Some(p)], &[zero_sample(depth)], n, depth, &[spot]));
            s.prune();
            let name = names.get(k).cloned().unwrap_or_else(|| format!("Alpha {}", k + 1));
            doc.channels.push(AlphaChannel::new(name, s));
        }
        // Channel options (overlay colour, opacity, colour indicates) and spot inks.
        if let Some(r) = file.resource(crate::channel_map::DISPLAY_INFO) {
            crate::channel_map::apply_display_info(&r.data, true, skip, &mut doc.channels);
        } else if let Some(r) = file.resource(crate::channel_map::DISPLAY_INFO_OLD) {
            crate::channel_map::apply_display_info(&r.data, false, skip, &mut doc.channels);
        }
        // Saved in Quick Mask mode: that channel becomes the document's Quick Mask again.
        if let Some(r) = file.resource(crate::channel_map::QUICK_MASK_INFO)
            && r.data.len() >= 2
            && let Some(k) = usize::from(u16::from_be_bytes([r.data[0], r.data[1]])).checked_sub(first)
            && k < doc.channels.len()
        {
            doc.quick_mask = Some(doc.channels.remove(k));
        }
    }

    // Layer comps (resource 1065 + per-layer `cmls`); the raw data stays for verbatim export.
    let raw_comps = doc.metadata.psd_resources.iter().find(|(id, _, _)| *id == crate::comps_map::LAYER_COMPS).map(|(_, _, d)| d.clone());
    let comp_warnings;
    (doc.layer_comps, doc.last_applied_comp, doc.last_document_state, comp_warnings) =
        crate::comps_map::decode_comps(raw_comps.as_deref().map(Vec::as_slice), &doc);
    cx.warnings.extend(comp_warnings);
    // Slices (resource 1050), after layer ids are known; the raw data stays for verbatim export.
    crate::slices_map::import(&mut doc);
    // Character and paragraph styles from the type layers' engine data.
    cx.warnings.extend(crate::text_styles_map::import(&mut doc));

    if ctl.cancelled() {
        return None;
    }
    ctl.progress(1.0);
    Some((doc, cx.warnings, cx.unsafe_for_editing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use photosplice_psd::{Compression, PsdError, Version, testgen};

    /// #5200: the Multichannel fallback checks its RGBA output against the budget before
    /// allocating it (here a 2x2 image, 16 bytes, against caps of 15 and 16 bytes).
    #[test]
    fn flat_fallback_refuses_an_output_over_the_cap() {
        let file = testgen::merged_only(Version::Psd, PsdMode::Multichannel, 8, Compression::Raw, 2, 2);
        assert!(file.composite_rgba8().is_err(), "Multichannel goes through the fallback");
        let merged = file.decode_merged();
        assert!(matches!(flat_composite(&file, Some(&merged), 15), Err(PsdError::LimitExceeded(_))));
        let img = flat_composite(&file, Some(&merged), 16).unwrap();
        assert_eq!(img.data.len(), 16);
    }

    /// #5200: a composite over the budget is not retried by the fallback (which allocated the
    /// refused buffer: 14.4 GB for this 60000x60000 Bitmap header).
    #[test]
    fn flat_fallback_does_not_retry_an_over_budget_composite() {
        let mut file = testgen::small(Version::Psb, Compression::Raw);
        file.header.color_mode = PsdMode::Bitmap;
        file.header.depth = 1;
        file.header.channels = 1;
        file.header.width = 60_000;
        file.header.height = 60_000;
        let merged = Ok(vec![0u8; 16]);
        let cap = photosplice_psd::compression::MAX_DECODED_BYTES;
        assert!(matches!(flat_composite(&file, Some(&merged), cap), Err(PsdError::LimitExceeded(_))));
    }

    /// #5202: a hostile name length ends the list instead of overflowing.
    #[test]
    fn unicode_names_stop_at_a_hostile_length() {
        let mut data = 1u32.to_be_bytes().to_vec();
        data.extend([0, b'A']);
        data.extend(u32::MAX.to_be_bytes());
        data.extend([0, b'B']);
        assert_eq!(photosplice_psd::resources::unicode_names(&data), ["A"]);
    }

    #[test]
    fn merged_plane_checks_offsets() {
        let all = [1u8, 2, 3, 4];
        assert_eq!(merged_plane(&all, 1, 2), Some(&[3u8, 4][..]));
        assert_eq!(merged_plane(&all, 2, 2), None);
        assert_eq!(merged_plane(&all, usize::MAX, 2), None);
    }

    use photosplice_psd::descriptor::UnicodeString;
    use photosplice_psd::resources::VersionInfo;
    use photosplice_psd::{ImageData, ImageResource};

    /// Resource 1057's data.
    fn version_info(writer: UnicodeString, reader: UnicodeString, has_real_merged_data: bool) -> Vec<u8> {
        VersionInfo { version: 1, has_real_merged_data, writer, reader, file_version: 1 }.to_bytes()
    }

    /// The 1057 PhotoSplice 0.9.18 (and PhotoCraft 0.1.0 to 0.7.0) wrote: CS6's names, NUL-terminated.
    fn version_info_cs6(has_real_merged_data: bool) -> Vec<u8> {
        version_info(UnicodeString::new_nul("Adobe Photoshop"), UnicodeString::new_nul("Adobe Photoshop CS6"), has_real_merged_data)
    }

    /// The 1057 PhotoSplice writes since: 2020's bytes, no NUL.
    fn version_info_2020(has_real_merged_data: bool) -> Vec<u8> {
        photosplice_psd::resources::version_info_resource(has_real_merged_data).data
    }

    /// An opaque 4 × 1 RGB document with the Reference spot oracles' channels in their order:
    /// "Spot A", "Alpha 1" and "Spot B", each holding 100, 25, 75 and 0 % in four columns.
    fn channels_document(depth: SampleType) -> Document {
        let mut doc = Document::with_background("old", Size::new(4, 1), ColorMode::Rgb, depth, photosplice_color::Color::rgb(1.0, 1.0, 1.0));
        let gray = PixelFormat::new(ColorMode::Grayscale, depth, false);
        let canvas = doc.bounds();
        let channel = |name: &str, spot: Option<(photosplice_color::Color, f32)>| {
            let mut s = Surface::new(gray);
            s.write_region(canvas, &[1.0, 0.25, 0.75, 0.0]);
            AlphaChannel { spot, ..AlphaChannel::new(name, s) }
        };
        doc.channels.push(channel("Spot A", Some((photosplice_color::Color::rgb(0.0, 0.627, 1.0), 0.0))));
        doc.channels.push(channel("Alpha 1", None));
        doc.channels.push(channel("Spot B", Some((photosplice_color::Color::rgb(1.0, 0.0, 0.627), 0.5))));
        doc
    }

    /// Each channel's values on an 8-bit scale.
    fn ink(doc: &Document) -> Vec<Vec<u8>> {
        doc.channels.iter().map(|c| c.surface.read_region(doc.bounds()).iter().map(|v| (v * 255.0).round() as u8).collect()).collect()
    }

    fn spots(doc: &Document) -> Vec<bool> {
        doc.channels.iter().map(|c| c.spot.is_some()).collect()
    }

    /// The extra planes after the three colour planes of an opaque 4 × 1 8-bit file.
    fn extra_planes(file: &PsdFile) -> Vec<u8> {
        file.decode_merged().unwrap().get(12..).unwrap().to_vec()
    }

    /// `doc` (opaque, 8 or 16-bit) saved the way earlier builds saved it: spot planes straight
    /// (the maximum = solid ink), `ids` as resource 1053 (none: removed) and `version_info` as
    /// resource 1057. `padded` lays DisplayInfo out in the 14-byte records of 0.9.18.
    fn as_earlier_build_saved(doc: &Document, ids: Option<&[u32]>, version_info: Vec<u8>, padded: bool) -> Vec<u8> {
        let mut file = crate::psd_export::document_to_psd(doc);
        assert!(!file.merged_has_alpha());
        file.resources.retain(|r| r.id != ids::ALPHA_IDS);
        if let Some(ids) = ids {
            file.resources.push(ImageResource::new(ids::ALPHA_IDS, ids.iter().flat_map(|i| i.to_be_bytes()).collect()));
        }
        for r in &mut file.resources {
            match r.id {
                ids::VERSION_INFO => r.data = version_info.clone(),
                crate::channel_map::DISPLAY_INFO if padded => {
                    let (version, records) = r.data.split_at(4);
                    r.data = version.iter().copied().chain(records.chunks(13).flat_map(|rec| rec.iter().copied().chain([0]))).collect();
                }
                _ => {}
            }
        }
        let mut planes = file.decode_merged().unwrap();
        let plane = planes.len() / usize::from(file.header.channels);
        for (k, c) in doc.channels.iter().enumerate() {
            if c.spot.is_some() {
                // At 8 and 16 bits the complement of a sample is that of each of its bytes.
                planes[(3 + k) * plane..(4 + k) * plane].iter_mut().for_each(|b| *b = !*b);
            }
        }
        file.image_data = ImageData::encode(Compression::Raw, &planes, &file.header).unwrap();
        file.to_bytes().unwrap()
    }

    /// A PSD stores spot ink as Reference's own PSDs do (0 = solid ink: the 100, 25, 75 and 0 %
    /// columns are 0, 191, 64, 255) and an alpha channel straight (255 = selected), and numbers
    /// the channels 3, 4, 5 in 1053 as Reference 27.11 does (storytold/photocraft@b92ac6fa).
    /// Opening it gives the same ink back.
    #[test]
    fn psd_stores_spot_ink_as_reference_does() {
        let doc = channels_document(SampleType::U8);
        let file = PsdFile::from_bytes(&crate::psd_export::document_to_psd(&doc).to_bytes().unwrap()).unwrap();
        assert_eq!(extra_planes(&file), [0, 191, 64, 255, 255, 64, 191, 0, 0, 191, 64, 255], "spot, alpha, spot");
        let ids: Vec<u32> = file.resource(ids::ALPHA_IDS).unwrap().data.chunks_exact(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
        assert_eq!(ids, [3, 4, 5]);
        assert!(!earlier_spot_planes(&file));
        let back = crate::import("x.psd", &file.to_bytes().unwrap()).unwrap().document;
        assert_eq!(ink(&back), ink(&doc));
        assert_eq!(spots(&back), spots(&doc));
    }

    /// What a case is called, its 1053 and 1057, and whether its DisplayInfo records are padded.
    type EarlierCase = (&'static str, Option<&'static [u32]>, Vec<u8>, bool);
    /// What a case is called, its 1053 and its 1057.
    type OtherCase = (&'static str, Option<&'static [u32]>, Option<Vec<u8>>);

    /// PSDs that earlier builds saved with spot channels store them straight. They open with the
    /// ink they had in those builds, whichever 1057 and 1053 numbering they carry. Saved again,
    /// they get Reference's polarity and numbering, and reopen with the same ink. (0.9.18's
    /// padded records misread every channel's options after the first, here Spot B's kind, as
    /// that build always did; its ink is kept.)
    #[test]
    fn spot_planes_from_earlier_builds_keep_their_ink() {
        for depth in [SampleType::U8, SampleType::U16] {
            let doc = channels_document(depth);
            let cases: [EarlierCase; 6] = [
                ("0.9.18", None, version_info_cs6(true), true),
                ("0.9.18, 13-byte records", None, version_info_cs6(true), false),
                ("without 1053", None, version_info_2020(true), false),
                ("1053 from 1", Some(&[1, 2, 3]), version_info_2020(true), false),
                ("1053 from 1, Maximize Compatibility off", Some(&[1, 2, 3]), version_info_2020(false), false),
                ("PhotoCraft 0.8.2 on", None, version_info(UnicodeString::new("Adobe Photoshop"), UnicodeString::new("Adobe Photoshop 2026"), true), false),
            ];
            for (what, ids, version_info, padded) in cases {
                let bytes = as_earlier_build_saved(&doc, ids, version_info, padded);
                assert!(earlier_spot_planes(&PsdFile::from_bytes(&bytes).unwrap()), "{what}");
                let opened = crate::import("old.psd", &bytes).unwrap().document;
                assert_eq!(ink(&opened), ink(&doc), "{depth:?} {what}: the ink earlier builds opened");
                assert!(spots(&opened)[0], "{depth:?} {what}");
                if !padded {
                    assert_eq!(spots(&opened), spots(&doc), "{depth:?} {what}");
                }
                let saved = crate::export(&opened, "old.psd", &crate::ExportOptions::default()).unwrap();
                let file = PsdFile::from_bytes(&saved.bytes).unwrap();
                assert!(!earlier_spot_planes(&file), "{what}");
                let again = crate::import("again.psd", &saved.bytes).unwrap().document;
                assert_eq!(ink(&again), ink(&doc), "{depth:?} {what}: saved again");
                assert_eq!(spots(&again), spots(&opened), "{depth:?} {what}: saved again");
            }
        }
    }

    /// A file with spots that no earlier build wrote is read in Reference's polarity (0 = solid
    /// ink): Reference's own numbering in 1053 (psd-tools cmyk-alpha-spot.psd lists 3, 2), or
    /// another writer's 1057 (psd-tools cmyk-spot.psd names psd-tools), no 1057, CS6's names
    /// without the NUL, or bytes after the 1057 fields.
    #[test]
    fn other_files_use_reference_polarity() {
        let doc = channels_document(SampleType::U8);
        let mut trailing = version_info_2020(true);
        trailing.extend([0, 0]);
        let cases: [OtherCase; 6] = [
            ("Reference numbering", Some(&[3, 4, 5]), Some(version_info_2020(true))),
            ("Reference numbering 3, 2", Some(&[3, 2, 6]), Some(version_info_2020(true))),
            ("psd-tools", None, Some(version_info(UnicodeString::new("psd-tools 1.10.0"), UnicodeString::new("psd-tools 1.10.0"), true))),
            ("no 1057", None, None),
            ("CS6 without a NUL", None, Some(version_info(UnicodeString::new("Adobe Photoshop"), UnicodeString::new("Adobe Photoshop CS6"), true))),
            ("bytes after the 1057 fields", None, Some(trailing)),
        ];
        for (what, ids, info) in cases {
            // Reference's polarity, as a save writes it.
            let mut file = crate::psd_export::document_to_psd(&doc);
            file.resources.retain(|r| r.id != ids::ALPHA_IDS && r.id != ids::VERSION_INFO);
            if let Some(ids) = ids {
                file.resources.push(ImageResource::new(ids::ALPHA_IDS, ids.iter().flat_map(|i| i.to_be_bytes()).collect()));
            }
            file.resources.extend(info.map(|d| ImageResource::new(ids::VERSION_INFO, d)));
            let bytes = file.to_bytes().unwrap();
            assert!(!earlier_spot_planes(&PsdFile::from_bytes(&bytes).unwrap()), "{what}");
            let opened = crate::import("x.psd", &bytes).unwrap().document;
            assert_eq!(ink(&opened), ink(&doc), "{what}");
            assert_eq!(spots(&opened), spots(&doc), "{what}");
        }
    }

    /// The rule needs a spot in DisplayInfo besides an earlier build's 1057 and 1053.
    #[test]
    fn the_earlier_build_rule_needs_a_spot() {
        let mut doc = channels_document(SampleType::U8);
        let old = PsdFile::from_bytes(&as_earlier_build_saved(&doc, None, version_info_2020(true), false)).unwrap();
        assert!(earlier_spot_planes(&old));
        let mut no_info = old.clone();
        no_info.resources.retain(|r| r.id != crate::channel_map::DISPLAY_INFO);
        assert!(!earlier_spot_planes(&no_info), "no DisplayInfo");
        doc.channels.retain(|c| c.spot.is_none());
        let alpha_only = PsdFile::from_bytes(&as_earlier_build_saved(&doc, None, version_info_2020(true), false)).unwrap();
        assert!(!earlier_spot_planes(&alpha_only), "alpha channels only");
    }
}
