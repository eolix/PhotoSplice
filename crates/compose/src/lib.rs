//! CPU reference compositor.
//!
//! Flattens a [`Document`] layer tree into straight-alpha RGBA (f32) for any rectangle. It encodes
//! Photoshop layer semantics in one place:
//! - blend modes, opacity × fill opacity, visibility
//! - layer masks with density
//! - clipping groups (clipped layers composite *atop* their base)
//! - pass-through vs isolated groups
//! - adjustment layers (applied to the composite below)
//! - fill layers, Dissolve
//!
//! This is the reference the GPU backend (milestone M5) must match within 1/255. Compositing
//! currently happens in display RGB. CMYK layers are read through the document's CMYK profile
//! (the built-in coated CMYK when untagged) and composited in sRGB; mode-native (CMYK/Lab)
//! compositing arrives with ICC in M8.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod adjust;
pub mod bounds;
mod cmyk;
pub mod effects;
pub mod fill_layout;
pub mod filter_mask;
pub mod gradient_fill;
mod knockout;
pub mod lab;
pub mod masks;
pub mod multichannel;
pub mod native;
pub mod native_lab;
pub mod pattern;
pub mod proxy;
pub mod psblend;
pub mod shape_paint;
pub mod shape_split;
pub mod spot;

use photosplice_color::blend::BlendMode;
use photosplice_doc::{Document, Fill, Layer, LayerContent, Pattern};
use photosplice_geom::Rect;
use photosplice_raster::{Rgba8Image, Surface};
use psblend as blend;

/// Straight-alpha RGBA float buffer covering a rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct Buffer {
    pub rect: Rect,
    pub px: Vec<[f32; 4]>,
}

impl Buffer {
    pub fn transparent(rect: Rect) -> Self {
        Self { rect, px: vec![[0.0; 4]; rect.width() as usize * rect.height() as usize] }
    }
    pub fn filled(rect: Rect, c: [f32; 4]) -> Self {
        Self { rect, px: vec![c; rect.width() as usize * rect.height() as usize] }
    }
    #[inline]
    pub fn get(&self, x: i32, y: i32) -> [f32; 4] {
        self.px[((y - self.rect.y0) as usize) * self.rect.width() as usize + (x - self.rect.x0) as usize]
    }
    pub fn to_rgba8(&self) -> Rgba8Image {
        let mut img = Rgba8Image::new(self.rect.width(), self.rect.height());
        let quantize = |out: &mut [[u8; 4]], src: &[[f32; 4]]| {
            for (o, p) in out.iter_mut().zip(src) {
                for (dst, v) in o.iter_mut().zip(p) {
                    *dst = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            }
        };
        let out = img.pixels.as_chunks_mut::<4>().0;
        // In parallel off wasm: a 24 MP composite took 120 ms on one core (the CPU canvas,
        // previews, thumbnails and 8-bit exports all come through here).
        #[cfg(not(target_arch = "wasm32"))]
        {
            use rayon::prelude::*;
            out.par_chunks_mut(16 * 1024).zip(self.px.par_chunks(16 * 1024)).for_each(|(o, p)| quantize(o, p));
        }
        #[cfg(target_arch = "wasm32")]
        quantize(out, &self.px);
        img
    }
    /// Flatten over an opaque background colour.
    pub fn over_background(&self, bg: [f32; 3]) -> Buffer {
        let mut out = self.clone();
        for p in &mut out.px {
            let a = p[3];
            for i in 0..3 {
                p[i] = p[i] * a + bg[i] * (1.0 - a);
            }
            p[3] = 1.0;
        }
        out
    }
}

/// Tile size for parallel rendering (tile results are independent).
pub const RENDER_TILE: i32 = 256;

/// Composite the whole document over `rect`, in parallel 256² tiles on
/// native targets (single-threaded on wasm).
pub fn render(doc: &Document, rect: Rect) -> Buffer {
    render_tiled(doc, rect, RENDER_TILE)
}

/// Most pixels one [`render`] call will produce (2^30, a 16 GiB buffer; 32768² px). Larger rects
/// (a hostile canvas size is up to 300000 px a side) return an empty buffer instead of aborting
/// on allocation; callers wanting more render in pieces.
pub const MAX_RENDER_PIXELS: u64 = 1 << 30;

/// [`render`] with an explicit tile size (tests check tile independence).
pub fn render_tiled(doc: &Document, rect: Rect, tile: i32) -> Buffer {
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    let cx = Ctx::for_doc(doc, &patterns);
    render_tiled_with(doc, rect, tile, &cx)
}

fn render_tiled_with(doc: &Document, rect: Rect, tile: i32, cx: &Ctx) -> Buffer {
    let tile = tile.max(1);
    // Lab documents mix Normal blending in CIELAB, as Photoshop does (psblend::LAB_MIX); 32-bit
    // documents don't clip Add / Divide or Hue / Saturation / Color / Luminosity at 1 (psblend::HDR).
    let lab = doc.mode == photosplice_color::ColorMode::Lab;
    // CMYK layers are read through the document's own CMYK profile (thread-local scope).
    let cmyk = cmyk_space(doc);
    let cmyk = cmyk.as_ref();
    if rect.is_empty() {
        return Buffer::transparent(rect);
    }
    // Refuse rects too large to hold: an empty buffer, not an allocation failure.
    if u64::from(rect.width()) * u64::from(rect.height()) > MAX_RENDER_PIXELS {
        return Buffer::transparent(Rect::EMPTY);
    }
    cx.set_fx_clip(rect);
    let run = |t: Rect| photosplice_color::convert::with_cmyk_space(cmyk, || in_blend_space(lab, doc.depth, || composite_doc(doc, t, cx)));
    if i64::from(rect.width()) <= i64::from(tile) && i64::from(rect.height()) <= i64::from(tile) {
        return run(rect);
    }
    // Effect maps are built once, here, before any tile needs them (#276).
    prepare_effects(&doc.layers, rect, cx, |f| {
        photosplice_color::convert::with_cmyk_space(cmyk, || in_blend_space(lab, doc.depth, f));
    });
    Buffer { rect, px: tiled(rect, tile, [0.0; 4], |t| run(t).px) }
}

/// Renders `rect` in `tile`-sized tiles with `run` (each returns its tile's pixels, row-major),
/// in parallel on native targets, into one row-major buffer. Tiles are written straight into
/// the output, one row of tiles (a band) at a time, so the peak is the output plus the tiles in
/// flight, not a second full-size copy.
fn tiled<P: Copy + Send + Sync>(rect: Rect, tile: i32, empty: P, run: impl Fn(Rect) -> Vec<P> + Sync) -> Vec<P> {
    let tile = tile.max(1);
    let w = rect.width() as usize;
    let mut out = vec![empty; w * rect.height() as usize];
    let band_tiles = |y0: i32| {
        let y1 = y0.saturating_add(tile).min(rect.y1);
        let mut v = Vec::new();
        let mut x = rect.x0;
        while x < rect.x1 {
            let x1 = x.saturating_add(tile).min(rect.x1);
            v.push(Rect::new(x, y0, x1, y1));
            x = x1;
        }
        v
    };
    let put = |band: &mut [P], y0: i32, t: Rect, part: &[P]| {
        let pw = t.width() as usize;
        for (row, src) in part.chunks_exact(pw.max(1)).enumerate() {
            let o = ((t.y0 - y0) as usize + row) * w + (t.x0 - rect.x0) as usize;
            if let Some(dst) = band.get_mut(o..o + pw) {
                dst.copy_from_slice(src);
            }
        }
    };
    let band_len = (w * tile as usize).max(1);
    #[cfg(not(target_arch = "wasm32"))]
    {
        use rayon::prelude::*;
        let bands = rect.height().div_ceil(tile as u32) as usize;
        if bands >= 2 * rayon::current_num_threads() {
            // Enough bands to keep every core busy: one band per task, its tiles in turn.
            out.par_chunks_mut(band_len).enumerate().for_each(|(i, band)| {
                let y0 = rect.y0 + i as i32 * tile;
                for t in band_tiles(y0) {
                    put(band, y0, t, &run(t));
                }
            });
        } else {
            // Few, wide bands: the tiles of each band in parallel.
            for (i, band) in out.chunks_mut(band_len).enumerate() {
                let y0 = rect.y0 + i as i32 * tile;
                let parts: Vec<(Rect, Vec<P>)> = band_tiles(y0).into_par_iter().map(|t| (t, run(t))).collect();
                for (t, part) in &parts {
                    put(band, y0, *t, part);
                }
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    for (i, band) in out.chunks_mut(band_len).enumerate() {
        let y0 = rect.y0 + i as i32 * tile;
        for t in band_tiles(y0) {
            put(band, y0, t, &run(t));
        }
    }
    out
}

/// A CMYK document's composite in its own inks: `[C, M, Y, K, alpha]` per pixel (ink amounts,
/// 1 = full ink; straight alpha), before any screen conversion.
pub struct InkBuffer {
    pub rect: Rect,
    pub px: Vec<[f32; 5]>,
}

/// [`render_bands`] for a CMYK document in its inks ([`InkBuffer`]): what its merged image and
/// flattened layers store, without a trip through screen RGB (which regenerates K). Other
/// documents' composites are separated through the default CMYK profile.
pub fn render_ink_bands<E>(doc: &Document, rect: Rect, band_rows: i32, mut sink: impl FnMut(InkBuffer) -> Result<(), E>) -> Result<(), E> {
    if doc.mode != photosplice_color::ColorMode::Cmyk {
        return render_bands(doc, rect, band_rows, |b| {
            let px = b.px.iter().map(|p| {
                let k = photosplice_color::convert::rgb_to_cmyk([p[0], p[1], p[2]]);
                [k[0], k[1], k[2], k[3], p[3]]
            });
            sink(InkBuffer { rect: b.rect, px: px.collect() })
        });
    }
    if rect.is_empty() {
        return Ok(());
    }
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    let cx = Ctx::for_doc(doc, &patterns);
    let space = cmyk_space(doc);
    let space = space.as_ref();
    let rows = band_rows_for(rect.width(), band_rows);
    let mut y = rect.y0;
    while y < rect.y1 {
        let y1 = y.saturating_add(rows).min(rect.y1);
        let band = Rect::new(rect.x0, y, rect.x1, y1);
        prepare_effects(&doc.layers, band, &cx, |f| photosplice_color::convert::with_cmyk_space(space, &mut *f));
        let px = tiled(band, RENDER_TILE, [0.0; 5], |t| {
            photosplice_color::convert::with_cmyk_space(space, || {
                cmyk::composite_document(&doc.layers, t, &cx).px.iter().map(|p| [1.0 - p[0], 1.0 - p[1], 1.0 - p[2], 1.0 - p[3], p[4]]).collect()
            })
        });
        sink(InkBuffer { rect: band, px })?;
        y = y1;
    }
    Ok(())
}

/// One tile of `doc`'s composite (inside the caller's colour scopes): CMYK documents are
/// composited in CMYK ([`cmyk`]), Multichannel ones over their printed inks.
fn composite_doc(doc: &Document, rect: Rect, cx: &Ctx) -> Buffer {
    if doc.mode == photosplice_color::ColorMode::Cmyk {
        return cmyk::render(&doc.layers, rect, cx);
    }
    let mut b = multichannel::backdrop(doc, rect);
    let ko = knockout::enter_document(doc, rect, cx);
    composite_stack(&doc.layers, &mut b, cx);
    if ko {
        knockout::leave();
    }
    b
}

/// Runs `f` with this thread's document blend flags set ([`psblend::LAB_MIX`], [`psblend::HDR`],
/// [`psblend::PICK_LEVELS`]),
/// then restores the values they had (also on unwind): a nested rayon job can run another tile
/// on this thread mid-composite, and clearing the flags there broke the outer tile (#1112).
fn in_blend_space<R>(lab: bool, depth: photosplice_color::SampleType, f: impl FnOnce() -> R) -> R {
    psblend::with_lab_mix(lab, || psblend::with_hdr(depth == photosplice_color::SampleType::F32, || psblend::with_pick_levels(depth, f)))
}

/// The document's own CMYK profile for reading its CMYK pixels, or the working CMYK when it has
/// none (`photosplice_color::convert::set_working_cmyk`); `None`: not a CMYK document, or the
/// built-in coated CMYK. Enter it with `photosplice_color::convert::with_cmyk_space` around code
/// that converts the document's CMYK pixels or colours to RGB.
pub fn cmyk_space(doc: &Document) -> Option<std::sync::Arc<photosplice_color::convert::CmykSpace>> {
    if doc.mode != photosplice_color::ColorMode::Cmyk {
        return None;
    }
    photosplice_color::convert::CmykSpace::for_profile(doc.icc_profile.as_ref())
}

/// Pixels per band of [`render_bands`] (a 14000 px wide band is ~600 rows, ~130 MB of f32).
pub const BAND_PIXELS: u64 = 8 << 20;

/// Composite `rect` in horizontal bands, top to bottom, handing each band to `sink` (tiles inside
/// a band render in parallel). Peak memory is one band instead of the whole composite, so huge
/// documents can be exported or displayed without a full-size float copy. `band_rows` of 0 picks
/// about [`BAND_PIXELS`] per band; bands are whole multiples of [`RENDER_TILE`] rows.
pub fn render_bands<E>(doc: &Document, rect: Rect, band_rows: i32, mut sink: impl FnMut(Buffer) -> Result<(), E>) -> Result<(), E> {
    if rect.is_empty() {
        return Ok(());
    }
    // Keep prepared pixels and compiled vector masks across bands without retaining any rendered band.
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    let cx = Ctx::for_doc(doc, &patterns);
    let rows = band_rows_for(rect.width(), band_rows);
    let mut y = rect.y0;
    while y < rect.y1 {
        let y1 = y.saturating_add(rows).min(rect.y1);
        sink(render_tiled_with(doc, Rect::new(rect.x0, y, rect.x1, y1), RENDER_TILE, &cx))?;
        y = y1;
    }
    Ok(())
}

/// Band height for [`render_bands`]: `requested` rounded up to whole tiles, or ~[`BAND_PIXELS`].
pub fn band_rows_for(width: u32, requested: i32) -> i32 {
    let want = if requested > 0 { i64::from(requested) } else { (BAND_PIXELS / u64::from(width.max(1))) as i64 };
    let tiles = (want + i64::from(RENDER_TILE) - 1) / i64::from(RENDER_TILE);
    (tiles.clamp(1, 1 << 16) * i64::from(RENDER_TILE)) as i32
}

/// The document's composite as a pixel surface in `fmt` (straight RGBA converted to its model
/// and depth), optionally flattened over an opaque `background`; rendered and written in bands,
/// so no full-size float composite is held. Tiles equal to the default pixel are pruned.
///
/// Fully transparent pixels are written as the default pixel. Converting transparent black
/// leaves colour behind in CMYK (K = 100%) and Lab (neutral a/b = 0.5), and those pixels would
/// otherwise count as content: the result would span the whole canvas.
///
/// A CMYK document flattened into CMYK keeps its composited inks ([`render_ink_bands`]), so
/// flattening doesn't round-trip its pixels through RGB (which regenerates K).
pub fn flatten_to_surface(doc: &Document, fmt: photosplice_color::PixelFormat, background: Option<[f32; 3]>) -> Surface {
    composite_to_surface(doc, doc.bounds(), fmt, background)
}

/// [`flatten_to_surface`] over `rect` only (the rest of the surface stays empty).
pub fn composite_to_surface(doc: &Document, rect: Rect, fmt: photosplice_color::PixelFormat, background: Option<[f32; 3]>) -> Surface {
    let mut s = Surface::new(fmt);
    let n = fmt.channels();
    let empty = s.default_pixel();
    let mut data = Vec::new();
    // A CMYK document flattened into CMYK keeps its composited inks (no trip through screen RGB).
    if doc.mode == photosplice_color::ColorMode::Cmyk && fmt.mode == photosplice_color::ColorMode::Cmyk {
        let space = cmyk_space(doc);
        let bg = background.map(|b| photosplice_color::convert::with_cmyk_space(space.as_ref(), || photosplice_color::convert::rgb_to_cmyk(b)));
        let _ = render_ink_bands(doc, rect, 0, |band| -> Result<(), ()> {
            data.clear();
            data.reserve(band.px.len() * n);
            for p in &band.px {
                let (inks, a) = match bg {
                    // Over an opaque background: mix the inks by coverage.
                    Some(b) => (std::array::from_fn(|c| b[c] + (p[c] - b[c]) * p[4]), 1.0),
                    None => ([p[0], p[1], p[2], p[3]], p[4]),
                };
                // Transparent pixels are the surface's empty pixel, so their tiles prune and a
                // merged or stamped layer is as big as its content.
                if fmt.alpha && (a <= 0.0 || a.is_nan()) && empty.len() == n {
                    data.extend_from_slice(&empty);
                    continue;
                }
                data.extend_from_slice(&inks);
                if fmt.alpha {
                    data.push(a);
                }
            }
            s.write_region(band.rect, &data);
            Ok(())
        });
        s.prune();
        return s;
    }
    // The composite separates back to CMYK through the document's own profile, the one its
    // pixels were read through.
    let cmyk = cmyk_space(doc);
    let _ = render_bands(doc, rect, 0, |band| -> Result<(), ()> {
        let band = match background {
            Some(bg) => band.over_background(bg),
            None => band,
        };
        data.clear();
        data.resize(band.px.len() * n, 0.0);
        photosplice_color::convert::with_cmyk_space(cmyk.as_ref(), || {
            for (p, out) in band.px.iter().zip(data.chunks_exact_mut(n)) {
                if fmt.alpha && (p[3] <= 0.0 || p[3].is_nan()) && empty.len() == n {
                    out.copy_from_slice(&empty);
                } else {
                    photosplice_raster::from_rgba_into(&fmt, *p, out);
                }
            }
        });
        s.write_region(band.rect, &data);
        Ok(())
    });
    s.prune();
    s
}

/// Composite the full canvas.
pub fn flatten(doc: &Document) -> Buffer {
    render(doc, doc.bounds())
}

/// Render an arbitrary subset: a single layer (e.g. for thumbnails), isolated.
pub fn render_layer(layer: &Layer, rect: Rect) -> Buffer {
    let mut buf = Buffer::transparent(rect);
    let patterns = pattern::PreparedPatterns::new(&[], pattern::PREPARED_PATTERN_BYTES);
    composite_stack(
        std::slice::from_ref(layer),
        &mut buf,
        &Ctx {
            canvas: rect,
            transfer: adjust::Transfer::Srgb,
            light: photosplice_doc::GlobalLight::default(),
            patterns: &patterns,
            mode: photosplice_color::ColorMode::Rgb,
            depth: photosplice_color::SampleType::F32,
            vector_masks: RenderVectorMasks::default(),
            fx_maps: Default::default(),
            fx_clip: Default::default(),
            fx_over_budget: false,
            doc: None,
            layer_keys: Default::default(),
        },
    );
    buf
}

/// [`render_layer`] in `doc`'s context: the layer alone over `rect`, with the document's patterns,
/// Global Light, colour mode, depth and canvas (fill layers and gradients are laid out on it), as
/// the canvas composites it. Bakes (Scripts › Flatten All Layer Effects) render through this so
/// the pixels match what was on screen. Rects past [`MAX_RENDER_PIXELS`] give an empty buffer.
pub fn render_layer_in(doc: &Document, layer: &Layer, rect: Rect) -> Buffer {
    if rect.is_empty() {
        return Buffer::transparent(rect);
    }
    if u64::from(rect.width()) * u64::from(rect.height()) > MAX_RENDER_PIXELS {
        return Buffer::transparent(Rect::EMPTY);
    }
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    // A lone layer, not one of the document's own (no per-document memo).
    let cx = Ctx { doc: None, ..Ctx::for_doc(doc, &patterns) };
    let lab = doc.mode == photosplice_color::ColorMode::Lab;
    let cmyk = cmyk_space(doc);
    let layers = std::slice::from_ref(layer);
    photosplice_color::convert::with_cmyk_space(cmyk.as_ref(), || {
        in_blend_space(lab, doc.depth, || {
            // CMYK documents composite in CMYK, as the canvas does.
            if doc.mode == photosplice_color::ColorMode::Cmyk {
                return cmyk::render(layers, rect, &cx);
            }
            let mut buf = Buffer::transparent(rect);
            composite_stack(layers, &mut buf, &cx);
            buf
        })
    })
}

/// Documents above this many pixels get thumbnails from a proxy (see [`proxy`]) when that is
/// faithful; smaller ones are reduced from the exact composite.
pub const PROXY_THUMBNAIL_PIXELS: u64 = 16 << 20;

/// Downscaled RGBA8 render of the document (area-averaged) for thumbnails, navigators and
/// histograms, at most `max_side` pixels on its longer side. Large documents are reduced from a
/// downsampled proxy (about twice the thumbnail's size), so a thumbnail of a 200 MP document
/// costs milliseconds and no full-size composite; the rest stream the exact composite in bands.
pub fn thumbnail(doc: &Document, max_side: u32) -> Rgba8Image {
    thumbnail_buffer(doc, max_side).to_rgba8()
}

/// Width and height of [`thumbnail`]`(doc, max_side)`.
pub fn thumbnail_size(doc: &Document, max_side: u32) -> (u32, u32) {
    let b = doc.bounds();
    let longest = b.width().max(b.height()).max(1);
    let scale = (max_side as f32 / longest as f32).min(1.0);
    (((b.width() as f32 * scale).round() as u32).max(1), ((b.height() as f32 * scale).round() as u32).max(1))
}

/// [`thumbnail`] as straight-alpha floats (for callers that colour-convert it first).
pub fn thumbnail_buffer(doc: &Document, max_side: u32) -> Buffer {
    let b = doc.bounds();
    let longest = b.width().max(b.height()).max(1);
    let (w, h) = thumbnail_size(doc, max_side);
    let k = longest / max_side.max(1).saturating_mul(2);
    if k >= 2 && doc.size.area() > PROXY_THUMBNAIL_PIXELS && proxy::proxy_faithful(doc) {
        render_reduced(&proxy::proxy_document(doc, k), w, h)
    } else {
        render_reduced(doc, w, h)
    }
}

/// The document's composite area-averaged (premultiplied) down to `w`×`h` (clamped to the
/// document size), rendered in bands so no full-size composite is held.
pub fn render_reduced(doc: &Document, w: u32, h: u32) -> Buffer {
    render_reduced_in_bands(doc, doc.bounds(), w, h, None, 0)
}

/// [`render_reduced`] of any area of the document plane, `rect`, which may lie past the canvas
/// (layer pixels there are kept until a crop deletes them). The buffer's rect is in output pixels
/// from (0, 0).
pub fn render_reduced_rect(doc: &Document, rect: Rect, w: u32, h: u32) -> Buffer {
    render_reduced_in_bands(doc, rect, w, h, None, 0)
}

/// The part of [`render_reduced`]`(doc, w, h)` that a change to `damage` (document pixels) can
/// affect: the output pixels whose source areas meet it, rendered from just those areas, with the
/// same values the whole reduction gives them. The buffer's rect is in output pixels (empty when
/// `damage` misses the document), so a reduced canvas texture can update only what a stroke touched.
pub fn render_reduced_damage(doc: &Document, w: u32, h: u32, damage: Rect) -> Buffer {
    render_reduced_in_bands(doc, doc.bounds(), w, h, Some(damage), 0)
}

/// [`render_reduced_rect`] (or, with `damage`, [`render_reduced_damage`]) of area `b` with an
/// explicit band height (see [`render_bands`]).
fn render_reduced_in_bands(doc: &Document, b: Rect, w: u32, h: u32, damage: Option<Rect>, band_rows: i32) -> Buffer {
    let (fw, fh) = (b.width() as usize, b.height() as usize);
    let (w, h) = (w.clamp(1, b.width().max(1)) as usize, h.clamp(1, b.height().max(1)) as usize);
    let full = Rect::from_xywh(0, 0, w as u32, h as u32);
    if fw == 0 || fh == 0 {
        return Buffer::transparent(if damage.is_some() { Rect::EMPTY } else { full });
    }
    // Output column / row of each document column / row: output pixel t covers [t·f/n, (t+1)·f/n).
    let span = |t: usize, f: usize, n: usize| (t * f / n, ((t + 1) * f / n).max(t * f / n + 1).min(f));
    // The output pixel whose span holds document column / row `x` (spans are contiguous: n <= f).
    let cell = |x: usize, f: usize, n: usize| ((x + 1) * n).saturating_sub(1) / f;
    // Output pixels to produce and the document area they cover.
    let out = match damage {
        None => full,
        Some(d) => {
            let d = d.intersect(&b);
            if d.is_empty() {
                return Buffer::transparent(Rect::EMPTY);
            }
            let (x0, x1) = ((d.x0 - b.x0) as usize, (d.x1 - b.x0) as usize);
            let (y0, y1) = ((d.y0 - b.y0) as usize, (d.y1 - b.y0) as usize);
            Rect::new(cell(x0, fw, w) as i32, cell(y0, fh, h) as i32, cell(x1 - 1, fw, w) as i32 + 1, cell(y1 - 1, fh, h) as i32 + 1)
        }
    };
    let (ox0, oy0, ow, oh) = (out.x0 as usize, out.y0 as usize, out.width() as usize, out.height() as usize);
    let (sx0, sx1) = (span(ox0, fw, w).0, span(ox0 + ow - 1, fw, w).1);
    let (sy0, sy1) = (span(oy0, fh, h).0, span(oy0 + oh - 1, fh, h).1);
    let src = Rect::new(b.x0 + sx0 as i32, b.y0 + sy0 as i32, b.x0 + sx1 as i32, b.y0 + sy1 as i32);
    if (w, h) == (fw, fh) {
        let mut px = render(doc, src);
        px.rect = out;
        return px;
    }
    let map = |f: usize, n: usize| {
        let mut m = vec![0u32; f];
        for t in 0..n {
            let (a, z) = span(t, f, n);
            m[a..z].fill(t as u32);
        }
        m
    };
    let (cols, rows) = (map(fw, w), map(fh, h));
    let cols = &cols[sx0..sx1];
    let mut acc = vec![[0.0f32; 4]; ow * oh];
    let ok: Result<(), ()> = render_bands(doc, src, band_rows, |band| {
        let (by0, by1) = ((band.rect.y0 - b.y0) as usize, (band.rect.y1 - b.y0) as usize);
        let (t0, t1) = (rows[by0] as usize, rows[by1 - 1] as usize + 1);
        let sw = sx1 - sx0;
        // Each output row sums its source rows in this band (in order, top to bottom).
        let sum_row = |t: usize, out: &mut [[f32; 4]]| {
            let (a, z) = span(t, fh, h);
            for y in a.max(by0)..z.min(by1) {
                let src = &band.px[(y - by0) * sw..(y - by0 + 1) * sw];
                for (p, &c) in src.iter().zip(cols) {
                    let o = &mut out[c as usize - ox0];
                    for i in 0..3 {
                        o[i] += p[i] * p[3];
                    }
                    o[3] += p[3];
                }
            }
        };
        let part = &mut acc[(t0 - oy0) * ow..(t1 - oy0) * ow];
        #[cfg(not(target_arch = "wasm32"))]
        {
            use rayon::prelude::*;
            part.par_chunks_mut(ow).enumerate().for_each(|(i, out)| sum_row(t0 + i, out));
        }
        #[cfg(target_arch = "wasm32")]
        for (i, out) in part.chunks_mut(ow).enumerate() {
            sum_row(t0 + i, out);
        }
        Ok(())
    });
    debug_assert!(ok.is_ok());
    for (i, p) in acc.iter_mut().enumerate() {
        let ((x0, x1), (y0, y1)) = (span(ox0 + i % ow, fw, w), span(oy0 + i / ow, fh, h));
        let n = ((y1 - y0) * (x1 - x0)).max(1) as f32;
        let a = p[3];
        *p = if a > 0.0 { [p[0] / a, p[1] / a, p[2] / a, a / n] } else { [0.0; 4] };
    }
    Buffer { rect: out, px: acc }
}

type VectorMaskSlot = std::sync::Arc<std::sync::OnceLock<photosplice_vector::CompiledVectorMask>>;

#[derive(Default)]
struct RenderVectorMasks {
    /// Compiled masks by content. Callers pass temporary clones (see `advanced.rs`), so an
    /// address cannot identify a mask: a dropped clone's address is reused by the next one.
    masks: std::sync::Mutex<Vec<(photosplice_doc::VectorMask, VectorMaskSlot)>>,
}

impl RenderVectorMasks {
    fn values(&self, mask: &photosplice_doc::VectorMask, rect: Rect) -> Vec<f32> {
        let slot = {
            let mut masks = self.masks.lock().unwrap_or_else(|e| e.into_inner());
            match masks.iter().find(|(m, _)| m == mask) {
                Some((_, slot)) => slot.clone(),
                None => {
                    let slot = VectorMaskSlot::default();
                    masks.push((mask.clone(), slot.clone()));
                    slot
                }
            }
        };
        // Compilation is sequential. Rendering can enter Rayon and must happen after
        // initialization, so waiting tiles cannot re-enter a slot still being built.
        let compiled = slot.get_or_init(|| photosplice_vector::CompiledVectorMask::new(mask));
        compiled.render(rect)
    }
}

/// Rendering context shared down the tree.
struct Ctx<'a> {
    /// Document canvas: fill layers and gradients are laid out relative to it, never to the render rect.
    canvas: Rect,
    /// Tone transfer used by adjustments that work in linear light.
    transfer: adjust::Transfer,
    /// Global light for layer effects.
    light: photosplice_doc::GlobalLight,
    /// Prepared document patterns, shared across all tiles and bands of this render call.
    patterns: &'a pattern::PreparedPatterns<'a>,
    /// The document's colour mode (channel restrictions name its channels).
    mode: photosplice_color::ColorMode,
    depth: photosplice_color::SampleType,
    vector_masks: RenderVectorMasks,
    /// Effect maps used by this render, by cache key: built before the parallel tiles (see
    /// [`prepare_effects`]) and held for the whole render (or band, for maps clipped to it: the
    /// `bool`), so eviction can't force a rebuild.
    fx_maps: std::sync::Mutex<std::collections::HashMap<u64, (std::sync::Arc<effects::FxMaps>, bool)>>,
    /// The rectangle being rendered (a band of [`render_bands`]); see [`effect_region`].
    fx_clip: std::sync::Mutex<Option<Rect>>,
    /// The whole-region effect maps of this render's layers wouldn't fit in the effect cache
    /// together ([`fx_over_budget`]), so local ones are clipped to the render rect.
    fx_over_budget: bool,
    /// The document being rendered (its layer tree keys [`LayerKeys`]); `None` for a lone layer.
    doc: Option<&'a Document>,
    /// Effect-map identities of this render's document layers (see [`LayerKeys`]).
    layer_keys: LayerKeys,
}

/// Memo of [`layer_identity`] for the layers of the document being rendered. The identity depends
/// on the layer alone, not on the tile, so it is computed once per layer per render instead of
/// once per tile. Only layers that sit in the document tree are memoised by address: the document
/// is borrowed for the whole render, so no other object can live at such an address. Temporary
/// copies ([`effects_unmasked`]) are never in the tree and always take the full path.
#[derive(Default)]
struct LayerKeys {
    /// Addresses of every layer in the document tree, collected on first use.
    in_doc: std::sync::OnceLock<std::collections::HashSet<usize>>,
    ids: std::sync::Mutex<std::collections::HashMap<usize, u64>>,
    /// Identities computed (tests count them).
    #[cfg(test)]
    built: std::sync::atomic::AtomicUsize,
}

impl LayerKeys {
    fn identity(&self, layer: &Layer, doc: Option<&Document>) -> u64 {
        let addr = std::ptr::from_ref(layer) as usize;
        let in_doc = doc.is_some_and(|d| self.in_doc.get_or_init(|| doc_layer_addresses(d)).contains(&addr));
        if in_doc {
            let mut ids = self.ids.lock().unwrap_or_else(|e| e.into_inner());
            // Computing an identity only hashes immutable layer data; it does not run Rayon
            // work or re-enter this memo. Keep the miss and insertion atomic across callers.
            *ids.entry(addr).or_insert_with(|| self.compute(layer))
        } else {
            self.compute(layer)
        }
    }

    fn compute(&self, layer: &Layer) -> u64 {
        use std::hash::Hasher;
        #[cfg(test)]
        self.built.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        layer_identity(layer, &mut h, &mut |_| {});
        h.finish()
    }
}

/// Addresses of all layers of `doc` (groups' children included).
fn doc_layer_addresses(doc: &Document) -> std::collections::HashSet<usize> {
    let mut out = std::collections::HashSet::new();
    let mut todo: Vec<&Layer> = doc.layers.iter().collect();
    while let Some(l) = todo.pop() {
        out.insert(std::ptr::from_ref(l) as usize);
        if let LayerContent::Group(g) = &l.content {
            todo.extend(g.children.iter());
        }
    }
    out
}

impl<'a> Ctx<'a> {
    fn for_doc(doc: &'a Document, patterns: &'a pattern::PreparedPatterns<'a>) -> Self {
        Self {
            doc: Some(doc),
            canvas: doc.bounds(),
            transfer: adjust::Transfer::for_document(doc.mode, doc.depth),
            light: doc.global_light,
            patterns,
            mode: doc.mode,
            depth: doc.depth,
            vector_masks: RenderVectorMasks::default(),
            fx_maps: Default::default(),
            fx_clip: Default::default(),
            fx_over_budget: fx_over_budget(&doc.layers, doc.bounds()),
            layer_keys: Default::default(),
        }
    }

    /// Start rendering `rect`: effect maps clipped to the previous rectangle are let go.
    fn set_fx_clip(&self, rect: Rect) {
        let mut clip = self.fx_clip.lock().unwrap_or_else(|e| e.into_inner());
        if *clip != Some(rect) {
            *clip = Some(rect);
            self.fx_maps.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, (_, clipped)| !*clipped);
        }
    }
}

/// Deepest group nesting [`prepare_effects`] walks (deeper layers build their maps on demand).
const PREPARE_DEPTH: u32 = 64;

/// Build the effect maps of every visible layer in `layers` (groups included) that can reach
/// `rect` before tiles render in parallel, layers concurrently on native targets, each build
/// inside `setting` (the tiles' thread-local colour setting). Tiles then only read finished maps:
/// none builds one while others need it (#276), and none duplicates another's build. Builds never
/// wait on each other (`cached_effect_maps`), so building them in parallel can't deadlock.
fn prepare_effects(layers: &[Layer], rect: Rect, cx: &Ctx, setting: impl Fn(&mut dyn FnMut()) + Sync) {
    let mut todo = Vec::new();
    effect_layers(layers, rect, 0, &mut todo);
    let build = |l: &std::borrow::Cow<Layer>| {
        setting(&mut || {
            let _ = effect_maps_in(l, rect, cx);
        });
    };
    #[cfg(not(target_arch = "wasm32"))]
    if todo.len() > 1 {
        use rayon::prelude::*;
        todo.par_iter().for_each(build);
        return;
    }
    todo.iter().for_each(build);
}

/// For a layer with effects whose layer or vector mask "hides effects" (Blending Options ›
/// Advanced Blending), the layer without those masks: its effects follow the unmasked layer,
/// and the masks then hide layer and effects together ([`effects_hiding_mask`]). `None` when the
/// masks shape the effects (Photoshop's default).
pub fn effects_unmasked(layer: &Layer) -> Option<Layer> {
    let lm = layer.mask_hides_effects && layer.mask.as_ref().is_some_and(|m| m.enabled);
    let vm = layer.vector_mask_hides_effects && layer.vector_mask.as_ref().is_some_and(|v| v.enabled);
    if !(lm || vm) || !effects::has_effects(layer) {
        return None;
    }
    let mut u = layer.clone();
    if lm {
        u.mask = None;
    }
    if vm {
        u.vector_mask = None;
    }
    Some(u)
}

/// Whether Blending Options › Advanced Blending changes how `layer` (with its clipping group
/// `clipped`) composites: a knockout, clipped layers blended one by one (Blend Clipped Layers as
/// Group off), interior effects blended as a group below 100 % Fill (at 100 % the GPU merges the
/// group in the layer's mode itself: `effects::merges_after_group`), Transparency Shapes Layer
/// off on a layer with effects or in one of the special eight blend modes ([`blend_layer_into`]),
/// or masks that hide its effects. The GPU compositor sends such documents to this CPU compositor. Layers at the
/// defaults never are.
pub fn advanced_active(layer: &Layer, clipped: &[Layer]) -> bool {
    let fx = effects::has_effects(layer);
    // Transparency Shapes Layer off changes the special eight's blend itself.
    let shapeless_blend = psblend::fill_is_special(layer.blend) && !matches!(layer.content, LayerContent::Adjustment(_));
    layer.knockout != photosplice_doc::Knockout::None
        || (!layer.blend_clipped && !matches!(layer.content, LayerContent::Adjustment(_)) && clipped.iter().any(|c| c.visible))
        || (layer.blend_interior && fx && layer.fill_opacity < 1.0)
        || (!layer.transparency_shapes && (fx || shapeless_blend))
        || effects_unmasked(layer).is_some()
}

/// The coverage of the masks [`effects_unmasked`] took off `layer`, over `rect` (row-major).
fn effects_hiding_mask(layer: &Layer, rect: Rect, cx: &Ctx) -> Vec<f32> {
    let n = rect.width() as usize * rect.height() as usize;
    let mut out = vec![1.0f32; n];
    if layer.mask_hides_effects
        && let Some(m) = layer.mask.as_ref().filter(|m| m.enabled)
    {
        let mut v = Vec::new();
        m.values_into(rect, &mut v);
        out.iter_mut().zip(&v).for_each(|(o, k)| *o *= k);
    }
    if layer.vector_mask_hides_effects
        && let Some(vm) = layer.vector_mask.as_ref().filter(|v| v.enabled)
    {
        out.iter_mut().zip(cx.vector_masks.values(vm, rect)).for_each(|(o, k)| *o *= k);
    }
    out
}

/// The visible layers of `layers` (groups included) with effects that can reach `rect`.
fn effect_layers<'l>(layers: &'l [Layer], rect: Rect, depth: u32, out: &mut Vec<std::borrow::Cow<'l, Layer>>) {
    let mut base_visible = true;
    for l in layers {
        if !l.clipped {
            base_visible = l.visible;
        }
        // A clipping group is drawn only when its base is.
        if !l.visible || !base_visible {
            continue;
        }
        if effects::has_effects(l) && !empty_in(l, rect) {
            // A layer whose masks hide its effects has them built from its unmasked self.
            out.push(effects_unmasked(l).map_or(std::borrow::Cow::Borrowed(l), std::borrow::Cow::Owned));
        }
        if let LayerContent::Group(g) = &l.content
            && depth < PREPARE_DEPTH
        {
            effect_layers(&g.children, rect, depth + 1, out);
        }
    }
}

/// Composite a sibling list (bottom→top) onto `backdrop`.
fn composite_stack(layers: &[Layer], backdrop: &mut Buffer, cx: &Ctx) {
    let mut i = 0;
    while i < layers.len() {
        let base = &layers[i];
        // Collect the clipping group: following layers with `clipped = true`.
        let mut j = i + 1;
        while j < layers.len() && layers[j].clipped && !base.clipped {
            j += 1;
        }
        let clipped = &layers[i + 1..j];
        if base.visible {
            composite_layer(base, clipped, backdrop, cx);
            if let (false, Some(q)) = (matches!(base.content, LayerContent::Adjustment(_)), adjustment_quantum(cx.depth))
                && cx.mode != photosplice_color::ColorMode::Lab
            {
                quantize_opaque(backdrop, q);
            }
            if let (LayerContent::Adjustment(_), Some(q)) = (&base.content, adjustment_quantum(cx.depth)) {
                if cx.mode == photosplice_color::ColorMode::Lab {
                    lab::quantize(backdrop, q);
                } else {
                    quantize(backdrop, q);
                }
            }
        }
        i = j.max(i + 1);
    }
}

/// Applies an adjustment layer's change to `buf`: on L, a, b in a Lab document where Photoshop
/// works there ([`lab`]), else on the screen colour.
fn apply_adjustment(adj: &photosplice_doc::Adjustment, buf: &mut Buffer, cx: &Ctx) {
    if cx.mode == photosplice_color::ColorMode::Lab && lab::native(adj) {
        lab::apply(adj, buf, cx.transfer, cx.depth);
    } else {
        if cx.mode == photosplice_color::ColorMode::Lab {
            // The others work on the screen colour: clip what lies outside sRGB first.
            lab::clip(buf);
        }
        adjust::apply_depth_mode(adj, buf, cx.transfer, Some(cx.depth), cx.mode);
    }
}

/// Steps per unit of an integer document's samples: Photoshop applies adjustment layers to
/// buffers of the document's depth (8-bit: 255 levels, 16-bit: 32768), so their result is
/// rounded there; a steep curve then amplifies the rounding of its input exactly as in
/// Photoshop (psd-tools adjustment_nested_composition_4: 9.6 → 5.1 % of pixels off;
/// exposure_grayscale passes). Blends stay in float (quantising them too made other files
/// worse).
pub fn adjustment_quantum(depth: photosplice_color::SampleType) -> Option<f32> {
    match depth {
        photosplice_color::SampleType::U8 => Some(255.0),
        photosplice_color::SampleType::U16 => Some(32768.0),
        photosplice_color::SampleType::F32 => None,
    }
}

/// Rounds the colour of fully opaque pixels to `q` steps: Photoshop composites an integer
/// document's layers into buffers of its depth, so every layer's result is rounded there; pixels
/// still see-through keep theirs (their straight colour isn't what is stored). Steep curves above
/// then amplify the same roundings (psd-tools adjustment_nested_composition_2 and _4: 1.1 → 0 and
/// 3.2 → 0.1 % of pixels off; Reference corpus bevel and glow combinations within a level; rounding
/// the see-through pixels too broke passthrough_blendmodes3).
fn quantize_opaque(b: &mut Buffer, q: f32) {
    for p in &mut b.px {
        if p[3] >= 1.0 {
            for v in p.iter_mut().take(3) {
                *v = (*v * q + 0.5).floor() / q;
            }
        }
    }
}

fn quantize(b: &mut Buffer, q: f32) {
    for p in &mut b.px {
        for v in p.iter_mut() {
            *v = (*v * q + 0.5).floor() / q;
        }
    }
}

/// Deterministic hash for Dissolve (document-coordinate based, so it is stable under tiling).
#[inline]
fn dissolve_noise(x: i32, y: i32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841) ^ 0x9e37_79b9;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    (h & 0xffff) as f32 / 65536.0
}

/// Whether the layer's effects (or knockout) cover the whole layer: Blending Options › Advanced
/// Blending › Transparency Shapes Layer off on a layer that has either (PSD `tsly`).
pub fn shapeless(layer: &Layer) -> bool {
    !layer.transparency_shapes && (layer.knockout != photosplice_doc::Knockout::None || effects::has_effects(layer))
}

/// Bounds of a layer's own pixels (union over group children; the canvas
/// for fill layers; an artboard's board).
pub fn layer_bounds(layer: &Layer, canvas: Rect) -> Rect {
    // Transparency Shapes Layer off: effects and knockout cover the whole layer (the canvas).
    if shapeless(layer) {
        return canvas;
    }
    match &layer.content {
        LayerContent::Group(g) if g.artboard.is_some() => g.artboard.as_ref().map_or(Rect::EMPTY, |a| a.rect),
        LayerContent::Group(g) => g.children.iter().filter(|c| c.visible).fold(frame_stroke_bounds(layer, canvas), |acc, c| {
            let b = layer_bounds(c, canvas);
            if b.is_empty() {
                acc
            } else if acc.is_empty() {
                b
            } else {
                acc.union(&b)
            }
        }),
        LayerContent::Fill(_) => canvas,
        _ => {
            let b = layer.surface().map_or(Rect::EMPTY, bounds::content_bounds);
            let b = match &layer.content {
                LayerContent::Shape(sh) => {
                    let p = shape_bounds(sh).map(|r| r.intersect(&canvas)).unwrap_or(Rect::EMPTY);
                    if !b.is_empty() && !p.is_empty() {
                        b.union(&p)
                    } else if !p.is_empty() {
                        p
                    } else {
                        b
                    }
                }
                _ => b,
            };
            // Effects follow a filled shape's outline, also where its fill is transparent.
            match effect_outline(layer).and_then(|_| paint_bounds(layer)).filter(|_| effects::has_effects(layer)) {
                Some(p) if !b.is_empty() => b.union(&p),
                Some(p) => p,
                None => b,
            }
        }
    }
}

/// Where a Reference Frame's stroke ([`shape_split::frame_shape`]) draws, within `canvas`; empty
/// for other layers.
fn frame_stroke_bounds(layer: &Layer, canvas: Rect) -> Rect {
    shape_split::frame_shape(layer).and_then(|sh| shape_bounds(&sh)).map_or(Rect::EMPTY, |r| r.intersect(&canvas))
}

/// Where a layer's effects take their shape from: [`layer_bounds`], except that a group's
/// children count with their own effects (a child's outside stroke shapes the group's drop
/// shadow and must not be cut off at the child's pixels, #3274).
pub fn effect_source_bounds(layer: &Layer, canvas: Rect) -> Rect {
    match &layer.content {
        LayerContent::Group(g) if g.artboard.is_none() && !shapeless(layer) => g.children.iter().filter(|c| c.visible).fold(Rect::EMPTY, |acc, c| {
            let m = if effects::has_effects(c) { effects::margin(c) } else { 0 };
            let b = effect_source_bounds(c, canvas);
            let b = if b.is_empty() { b } else { b.inflate(m) };
            if b.is_empty() {
                acc
            } else if acc.is_empty() {
                b
            } else {
                acc.union(&b)
            }
        }),
        _ => layer_bounds(layer, canvas),
    }
}

/// The path a shape layer's effects are shaped by: its fill path. Photoshop builds a filled
/// shape's layer effects from its vector outline, not from its pixels: a stroke runs along the
/// whole path even where a gradient fill fades out (psd-tools stroke-effects). `None` for other
/// layers, shapes without fill, empty and inverted paths, and shapes whose vector stroke reaches
/// past the path (their pixels give the outline: psd-tools double-stroke-effects), and shapes
/// with a density or feather.
pub fn effect_outline(layer: &Layer) -> Option<&photosplice_doc::vector::Path> {
    let LayerContent::Shape(sh) = &layer.content else { return None };
    let stroke_inside = sh.stroke.as_ref().is_none_or(|s| s.width <= 0.0 || s.align == photosplice_doc::vector::StrokeAlign::Inside);
    // A soft (feathered or less dense) fill's own alpha is its outline.
    (sh.fill.is_some() && stroke_inside && !sh.path.is_empty() && !sh.path.inverted && !sh.has_soft_mask()).then_some(&sh.path)
}

/// The shape a layer's effects are built from over `rect` (row-major): its content's alpha
/// (masks applied); for shapes with an [`effect_outline`], the outline's coverage. Reference
/// builds a filled shape's effects from its path whatever the fill's opacity: an Outside 3 px
/// stroke reaches past an Angle gradient's faded edge, and 1 px strokes follow the outline where
/// the fill fades out (psd-tools stroke-effects, pixels off 2.69 → 1.50 %). Where the fill is
/// opaque all around, the alpha is Reference's own rasterization of that path, so it stands in
/// wherever it agrees with ours to a fraction of a pixel (psd-tools shape-fx2, whose Align Edges
/// pentagon our coverage puts up to 7/255 off; with the alpha 1/255). The path is the one drawn,
/// snapped to the grid under Align Edges.
fn effect_shape(layer: &Layer, rect: Rect, cx: &Ctx) -> Vec<f32> {
    let n = rect.width() as usize * rect.height() as usize;
    // Transparency Shapes Layer off: the effects take the whole layer as their shape (its masks
    // still apply).
    if !layer.transparency_shapes {
        return mask_vals(layer, rect, cx).unwrap_or_else(|| vec![1.0; n]);
    }
    let Some(path) = effect_outline(layer).filter(|_| n > 0) else {
        return render_content(layer, rect, cx).map(|b| b.px.iter().map(|p| p[3]).collect()).unwrap_or_else(|| vec![0.0; n]);
    };
    // Unmasked: the masks scale the shape, they aren't the fill's transparency.
    let a: Vec<f32> = layer.surface().map(|s| surface_to_buffer(s, rect).px.iter().map(|p| p[3]).collect()).unwrap_or_else(|| vec![0.0; n]);
    // The fill's own paint, for its opacity (pattern fills: none, see below).
    let (cov, fill) = match &layer.content {
        LayerContent::Shape(sh) => {
            let cb = (f64::from(cx.canvas.x0), f64::from(cx.canvas.y0), f64::from(cx.canvas.x1), f64::from(cx.canvas.y1));
            let drawn = photosplice_vector::fill_path(sh);
            let pb = drawn.control_bounds().unwrap_or(cb);
            let fill = sh.fill.as_ref().filter(|f| !matches!(f, photosplice_doc::Fill::Pattern { .. })).map(|f| photosplice_vector::Paint::from_fill(f, pb, cb));
            (photosplice_vector::path_coverage(&drawn, rect), fill)
        }
        _ => (photosplice_vector::path_coverage(path, rect), None),
    };
    let mv = mask_vals(layer, rect, cx);
    let (w, h) = (rect.width() as usize, rect.height() as usize);
    let mut out = vec![0.0; n];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let (l, c) = (a[i], cov[i]);
            let v = if c >= 1.0 - 1e-3 {
                // A pixel the outline covers is inside, whatever the fill's opacity.
                1.0
            } else if l <= 0.0 && c <= 0.0 {
                0.0
            } else if let Some(p) = &fill {
                // Reference's alpha where the fill is opaque around the pixel (not beside an
                // Angle gradient's seam, say) and it agrees with the path; else the path.
                let (px, py) = (f64::from(rect.x0) + x as f64 + 0.5, f64::from(rect.y0) + y as f64 + 0.5);
                let opaque = (0..9).all(|k| p.at(px + f64::from(k % 3 - 1), py + f64::from(k / 3 - 1))[3] > 0.99);
                if opaque && (l - c).abs() < 0.35 { l } else { c }
            } else {
                // A pattern's opacity isn't at hand: the alpha, completed by the path as far as
                // the fill (the largest alpha around) is see-through.
                let mut f = 0.0f32;
                for yy in y.saturating_sub(1)..(y + 2).min(h) {
                    for xx in x.saturating_sub(1)..(x + 2).min(w) {
                        f = f.max(a.get(yy * w + xx).copied().unwrap_or(0.0));
                    }
                }
                (l + (1.0 - f.min(1.0)) * c).clamp(0.0, 1.0)
            };
            out[i] = v * mask_k(&mv, i);
        }
    }
    out
}

/// The frame layer-effect gradients and linked patterns are laid out in: a shape layer's curves
/// (`shape_effect_frame`), else the layer's bounds, a pixel layer's without the faint rows and columns at its anti-aliased
/// edges ([`EFFECT_FRAME_ALPHA`]). Reference spans an aligned gradient over the pixels that are
/// mostly covered (ag-psd gradient-mode: a 90° Perceptual overlay on a disc whose top and bottom
/// rows are 17 % and 13 % covered runs between the rows inside them, 3.3/255 off → 1.0).
pub fn effect_frame(layer: &Layer, canvas: Rect) -> Rect {
    if let Some(p) = shape_effect_frame(layer) {
        return p;
    }
    let b = layer_bounds(layer, canvas);
    match &layer.content {
        LayerContent::Raster(s) if !b.is_empty() && !shapeless(layer) => trim_faint_edges(s, b),
        _ => b,
    }
}

/// Edge alpha below which a pixel layer's outermost rows and columns don't count towards the
/// frame its effect gradients span: half covered (the corpus only shows that 17 % doesn't count).
pub const EFFECT_FRAME_ALPHA: f32 = 0.5;

/// `b` without up to [`MAX_FAINT_TRIM`] rows and columns on each side whose alpha stays below
/// [`EFFECT_FRAME_ALPHA`]. A layer without alpha keeps its bounds.
fn trim_faint_edges(s: &Surface, b: Rect) -> Rect {
    let fmt = s.format();
    if !fmt.alpha {
        return b;
    }
    let a = fmt.channels() - 1;
    let mut px = vec![0.0f32; fmt.channels()];
    let mut faint = |xs: std::ops::Range<i32>, ys: std::ops::Range<i32>| {
        for y in ys {
            for x in xs.clone() {
                s.read_pixel(x, y, &mut px);
                if px.get(a).copied().unwrap_or(1.0) >= EFFECT_FRAME_ALPHA {
                    return false;
                }
            }
        }
        true
    };
    let mut r = b;
    for _ in 0..MAX_FAINT_TRIM {
        if r.height() > 1 && faint(r.x0..r.x1, r.y0..r.y0 + 1) {
            r.y0 += 1;
        }
        if r.height() > 1 && faint(r.x0..r.x1, r.y1 - 1..r.y1) {
            r.y1 -= 1;
        }
        if r.width() > 1 && faint(r.x0..r.x0 + 1, r.y0..r.y1) {
            r.x0 += 1;
        }
        if r.width() > 1 && faint(r.x1 - 1..r.x1, r.y0..r.y1) {
            r.x1 -= 1;
        }
    }
    r
}

/// The most rows or columns [`trim_faint_edges`] takes off each side: an anti-aliased edge is a
/// pixel or two, and a faint layer then costs four short scans rather than a full one.
const MAX_FAINT_TRIM: usize = 2;

/// A shape layer's path control bounds, truncated to whole pixels: where its effects reach
/// beyond its pixels (an outline whose fill is transparent).
pub fn paint_bounds(layer: &Layer) -> Option<Rect> {
    let LayerContent::Shape(sh) = &layer.content else { return None };
    let (x0, y0, x1, y1) = sh.path.control_bounds()?;
    let r = Rect::new(x0.floor() as i32, y0.floor() as i32, x1.floor() as i32, y1.floor() as i32);
    (!r.is_empty()).then_some(r)
}

/// The frame a shape layer's effect gradients and linked patterns are laid out in: the extent of
/// its curves (not its control points: their handles can reach well past the curve), each edge
/// truncated to whole pixels, whether or not Align Edges is on. Path coordinates are 16.16 fixed
/// point in the file, so one stored as 82.9999924 is 83. Reference kit shape-frames: a
/// curve's handles 1 px past it don't widen the frame; a rectangle at x 20.6–60.6 spans 20–60
/// with or without Align Edges (whose aligned path is 21–61). psd-tools shape-fx2's −45°
/// overlay spans the 0.92–29.61 path as 0–29, not the 1–30 of its pixels.
fn shape_effect_frame(layer: &Layer) -> Option<Rect> {
    let LayerContent::Shape(sh) = &layer.content else { return None };
    let (x0, y0, x1, y1) = photosplice_vector::align::tight_bounds(&sh.path)?;
    let px = |v: f64| ((v * 65536.0).round() / 65536.0).floor() as i32;
    let r = Rect::new(px(x0), px(y0), px(x1), px(y1));
    (!r.is_empty()).then_some(r).or_else(|| paint_bounds(layer))
}

/// The bounding box of a shape layer's vector content: its path control bounds plus stroke width
/// (and the reach of a soft fill).
pub fn shape_bounds(sh: &photosplice_doc::ShapeLayer) -> Option<Rect> {
    if sh.fill.is_none() && sh.stroke.as_ref().is_none_or(|s| s.width <= 0.0 || s.opacity <= 0.0) {
        return None;
    }
    let (x0, y0, x1, y1) = sh.path.control_bounds()?;
    let stroke_margin = sh.stroke.as_ref().filter(|s| s.opacity > 0.0).map_or(0.0, |s| s.width.ceil()) as i32;
    let r = Rect::new(x0.floor() as i32, y0.floor() as i32, x1.ceil() as i32, y1.ceil() as i32).inflate(stroke_margin);
    if r.is_empty() {
        return None;
    }
    // A soft fill reaches past the path: by its feather, or everywhere below 100 % density.
    if sh.fill.is_some() && sh.has_soft_mask() {
        if sh.density.is_finite() && sh.density < 1.0 {
            return Some(Rect::new(i32::MIN / 4, i32::MIN / 4, i32::MAX / 4, i32::MAX / 4));
        }
        let feather = photosplice_vector::feather::feather_sigma(sh.feather);
        return Some(r.union(&photosplice_vector::feather::path_area(&sh.path, feather)));
    }
    Some(r)
}

/// The layer's effective mask over `rect` (row-major), read once per tile: the pixel mask
/// times the rasterized vector mask.
fn mask_vals(layer: &Layer, rect: Rect, cx: &Ctx) -> Option<Vec<f32>> {
    // Feathers blur across tiles: read the cached, canvas-wide combined mask.
    if masks::has_feather(layer)
        && let Some(s) = masks::combined_mask(layer, cx.canvas)
    {
        let mut v = Vec::new();
        s.read_region_into(rect, &mut v);
        return Some(v);
    }
    let vector = layer.vector_mask.as_ref().map(|vm| cx.vector_masks.values(vm, rect));
    let Some(m) = layer.mask.as_ref() else { return vector };
    let mut v = Vec::new();
    m.values_into(rect, &mut v);
    if let Some(vm) = vector {
        for (a, b) in v.iter_mut().zip(vm) {
            *a *= b;
        }
    }
    Some(v)
}

#[inline]
fn mask_k(m: &Option<Vec<f32>>, i: usize) -> f32 {
    m.as_ref().map_or(1.0, |v| v[i])
}

/// Render a layer's own content (no blending into the backdrop yet) into an isolated buffer.
/// Returns None for layers that operate on the backdrop (adjustments, pass-through groups).
fn render_content(layer: &Layer, rect: Rect, cx: &Ctx) -> Option<Buffer> {
    let mut buf = match &layer.content {
        LayerContent::Group(g) => {
            let mut b = Buffer::transparent(rect);
            // An isolated group: knockouts inside stop at its (transparent) start.
            let ko = knockout::enter(&b, true);
            composite_stack(&g.children, &mut b, cx);
            if ko {
                knockout::leave();
            }
            b
        }
        LayerContent::Fill(f) => match &layer.fill_cache {
            // Photoshop's own rendering, valid while the fill is unchanged.
            Some(c) if c.fill == *f => surface_to_buffer(&c.surface, rect),
            _ => {
                let frame = fill_frame(layer, cx.canvas);
                render_fill_quantized(f, rect, frame, fill_pattern_anchor(layer, frame), cx.patterns, adjustment_quantum(cx.depth))
            }
        },
        LayerContent::Adjustment(_) => return None,
        _ => match layer.surface() {
            Some(s) => surface_to_buffer(s, rect),
            None => Buffer::transparent(rect),
        },
    };
    if let Some(m) = mask_vals(layer, rect, cx) {
        for (p, k) in buf.px.iter_mut().zip(&m) {
            p[3] *= k;
        }
    }
    // A Frame's stroke lies over its masked content; the frame doesn't clip it.
    if let Some(stroke) = shape_split::frame_stroke(layer, cx.canvas, cx.depth, shape_patterns(cx, layer)) {
        blend_into(&mut buf, &surface_to_buffer(&stroke, rect), BlendMode::Normal, 1.0);
    }
    Some(buf)
}

/// The shape `layer`'s effect maps are built from over `rect` (row-major; for the GPU
/// compositor): its content's alpha (masks applied), joined with the [`effect_outline`] of a
/// filled shape. Zero for adjustment layers.
///
/// See also [`stroke_frame`].
pub fn layer_shape(doc: &Document, layer: &Layer, rect: Rect) -> Vec<f32> {
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    let cx = Ctx::for_doc(doc, &patterns);
    effect_shape(layer, rect, &cx)
}

/// The frame a gradient stroke `st` of `layer` is laid out in (`effects::FxMaps::stroke_frame`:
/// aligned with the layer or not, resolved), from the layer's cached effect maps; `None` when
/// `st` isn't a gradient stroke of the layer. For the GPU compositor.
pub fn stroke_frame(doc: &Document, layer: &Layer, st: &photosplice_doc::StrokeFx) -> Option<Rect> {
    if !matches!(st.paint, photosplice_doc::FxPaint::Gradient(_)) || !effects::has_effects(layer) {
        return None;
    }
    let patterns = pattern::PreparedPatterns::new(&doc.patterns, pattern::PREPARED_PATTERN_BYTES).in_mode(doc.pixel_format().mode);
    let cx = Ctx::for_doc(doc, &patterns);
    effect_maps_in(layer, doc.bounds(), &cx).stroke_frame(st, doc.bounds())
}

pub fn surface_to_buffer(s: &Surface, rect: Rect) -> Buffer {
    let mut px = vec![[0.0f32; 4]; rect.width() as usize * rect.height() as usize];
    s.read_rgba_unclamped_into(rect, &mut px);
    Buffer { rect, px }
}

/// The frame a fill layer's gradient is laid out in ("Align with layer", Photoshop's default):
/// the layer's bounds, i.e. the area its masks reveal: a hide-all pixel mask's painted area, or
/// the vector mask's path; otherwise the canvas.
pub fn fill_frame(layer: &Layer, canvas: Rect) -> Rect {
    let mut frame = canvas;
    // "Align with layer" off: the canvas (the Gradient tool's live gradients).
    if let LayerContent::Fill(Fill::Gradient { align: false, .. }) = &layer.content {
        return frame;
    }
    if let Some(m) = &layer.mask
        && m.enabled
        && m.surface.default_pixel().first().is_some_and(|v| *v <= 0.0)
    {
        let b = bounds::content_bounds(&m.surface).intersect(&canvas);
        if !b.is_empty() {
            frame = b;
        }
    }
    if let Some(vm) = &layer.vector_mask
        && vm.enabled
        && !vm.path.inverted
        && let Some((x0, y0, x1, y1)) = vm.path.control_bounds()
    {
        let b = Rect::new(x0.floor() as i32, y0.floor() as i32, x1.ceil() as i32, y1.ceil() as i32).intersect(&frame);
        if !b.is_empty() {
            frame = b;
        }
    }
    frame
}

/// A fill layer's content over `canvas`, laid out in the frame its masks give it (as the
/// compositor does) but without applying the masks: the pixels a PSD fill layer stores.
pub fn render_fill_content(layer: &Layer, f: &Fill, canvas: Rect, patterns: &[Pattern]) -> Buffer {
    let prepared = pattern::PreparedPatterns::new(patterns, pattern::PREPARED_PATTERN_BYTES);
    let frame = fill_frame(layer, canvas);
    render_fill(f, canvas, frame, fill_pattern_anchor(layer, frame), &prepared)
}

/// Where a fill layer's linked pattern tiles from (before its phase): the layer's effects
/// reference point (PSD `fxrp`), which moves with the layer, else the top-left of its `frame`
/// ([`fill_frame`]). Measured on the pattern kit's fill layers clipped by a vector mask at
/// (20, 20): Reference tiles from `fxrp` plus the phase, exactly, before and after a move by
/// (13, 7) (which moves `fxrp` and keeps the phase); an unlinked pattern stays at the canvas
/// origin plus the phase.
pub fn fill_pattern_anchor(layer: &Layer, frame: Rect) -> (f64, f64) {
    match layer.effects.reference {
        Some((x, y)) if x.is_finite() && y.is_finite() => (x, y),
        _ if frame.is_empty() => (0.0, 0.0),
        _ => (f64::from(frame.x0), f64::from(frame.y0)),
    }
}

/// A fill layer's pixels over `canvas` in a CMYK document, as ink amounts `[C, M, Y, K, alpha]`
/// (row-major), the way the CMYK compositor renders them: a solid colour keeps its own inks and
/// a gradient interpolates its stops' inks, so a CMYK file is written without a lossy round trip
/// through RGB. Run inside the document's [`photosplice_color::convert::with_cmyk_space`] scope.
pub fn render_fill_inks(layer: &Layer, f: &Fill, canvas: Rect, patterns: &[Pattern]) -> Vec<[f32; 5]> {
    let prepared = pattern::PreparedPatterns::new(patterns, pattern::PREPARED_PATTERN_BYTES);
    cmyk::fill_in(layer, f, canvas, canvas, &prepared).px.iter().map(|p| [1.0 - p[0], 1.0 - p[1], 1.0 - p[2], 1.0 - p[3], p[4]]).collect()
}

/// [`render_fill_quantized`] with a dithered gradient kept in float.
fn render_fill(f: &Fill, rect: Rect, canvas: Rect, anchor: (f64, f64), patterns: &pattern::PreparedPatterns<'_>) -> Buffer {
    render_fill_quantized(f, rect, canvas, anchor, patterns, None)
}

/// `quantum`: the document depth's levels, which a dithered gradient is rounded to
/// ([`gradient_fill::render_quantized`]); `None` keeps it in float. A linked pattern tiles from
/// `anchor` ([`fill_pattern_anchor`]).
fn render_fill_quantized(f: &Fill, rect: Rect, canvas: Rect, anchor: (f64, f64), patterns: &pattern::PreparedPatterns<'_>, quantum: Option<f32>) -> Buffer {
    match f {
        Fill::Solid(c) => {
            let rgb = c.to_rgb_unclamped();
            Buffer::filled(rect, [rgb[0], rgb[1], rgb[2], c.alpha])
        }
        // Gradient geometry relative to the layer's frame, independent of the render rect.
        Fill::Gradient { .. } => Buffer { rect, px: gradient_fill::render_quantized(f, rect, canvas, quantum) },
        // Laid out from the anchor when linked; transparent if the pattern is missing.
        Fill::Pattern { name, scale, id, angle, link, phase } => match patterns.get(id, name) {
            Some(tile) => Buffer { rect, px: pattern::render(&tile, &pattern::Placement::anchored(anchor, *link, *phase, *scale, *angle), rect) },
            None => Buffer::transparent(rect),
        },
    }
}

/// `true` when a pixel-backed layer has nothing to contribute in `rect`:
/// no allocated tiles there, a transparent default, and no effects (which
/// could reach in from outside). Clipped layers depend on the base, so they
/// vanish with it.
fn empty_in(layer: &Layer, rect: Rect) -> bool {
    if effects::has_effects(layer) {
        // Effects reach at most `margin` beyond the layer's pixels (when it is transparent
        // outside them; a group's from its children with their effects): render tiles away from a
        // small text layer skip it entirely.
        let canvas = Rect::new(i32::MIN / 4, i32::MIN / 4, i32::MAX / 4, i32::MAX / 4);
        let bounds = shapeless_stroke_bounds(layer).unwrap_or_else(|| effect_source_bounds(layer, canvas));
        return transparent_outside(layer) && bounds.inflate(effects::margin(layer)).intersect(&rect).is_empty();
    }
    match &layer.content {
        LayerContent::Raster(_) | LayerContent::Text(_) | LayerContent::Shape(_) | LayerContent::Smart(_) => match layer.surface() {
            Some(s) => !s.has_tiles_in(rect) && s.default_pixel().last().is_some_and(|a| *a <= 0.0) && s.format().alpha,
            None => true,
        },
        _ => false,
    }
}

/// For the narrow `tsly=0` case where only local stroke effects are enabled, the effects cannot
/// contribute outside the stroke reach from the layer's pixels. Other `tsly=0` effects can cover
/// the full layer, and advanced blending can change the backdrop independently of those pixels.
fn shapeless_stroke_bounds(layer: &Layer) -> Option<Rect> {
    use photosplice_doc::Knockout;

    if layer.transparency_shapes
        || layer.knockout != Knockout::None
        || layer.blend_interior
        || layer.clipped
        || !layer.blend_if.is_default()
        || layer.mask.as_ref().is_some_and(|m| m.enabled)
        || layer.vector_mask.as_ref().is_some_and(|m| m.enabled)
        || !transparent_outside(layer)
        || !effects::maps_are_local(layer)
    {
        return None;
    }

    if !layer.effects.enabled
        || !layer.effects.items.iter().any(|e| e.enabled())
        || layer.effects.items.iter().any(|e| e.enabled() && !matches!(e, photosplice_doc::Effect::Stroke(_)))
    {
        return None;
    }

    match &layer.content {
        LayerContent::Raster(_) | LayerContent::Text(_) | LayerContent::Shape(_) | LayerContent::Smart(_) => {
            let b = layer.surface().map_or(Rect::EMPTY, bounds::content_bounds);
            // A filled shape's effects follow its outline, also where its fill is transparent (as
            // in `layer_bounds`).
            Some(match effect_outline(layer).and_then(|_| paint_bounds(layer)) {
                Some(p) if !b.is_empty() => b.union(&p),
                Some(p) => p,
                None => b,
            })
        }
        _ => None,
    }
}

/// Blending Options › Channels as per-channel weights over display RGB (1 = the layer's result,
/// 0 = the backdrop's value kept), or `None` when every channel blends. RGB documents map R, G, B
/// directly and a grayscale document's single channel covers all three; other modes composite in
/// display RGB, where a restriction to their own channels has no exact equivalent, so it is
/// ignored there.
pub fn channel_weights(layer: &Layer, mode: photosplice_color::ColorMode) -> Option<[f32; 3]> {
    use photosplice_color::ColorMode as M;
    let x = layer.excluded_channels;
    if x == 0 {
        return None;
    }
    let keep = |bit: u32| if x & (1 << bit) != 0 { 0.0 } else { 1.0 };
    match mode {
        M::Rgb => Some([keep(0), keep(1), keep(2)]),
        M::Grayscale | M::Duotone => Some([keep(0); 3]),
        _ => None,
    }
    .filter(|w| w != &[1.0; 3])
}

/// Put back the backdrop's values in the channels a layer leaves out (`w` from
/// [`channel_weights`]); alpha stays the layer's result.
fn restore_channels(out: &mut Buffer, before: &Buffer, w: [f32; 3]) {
    for (p, b) in out.px.iter_mut().zip(&before.px) {
        for c in 0..3 {
            p[c] = b[c] + (p[c] - b[c]) * w[c];
        }
    }
}

/// Where `layer`'s composite (its pixels and effects; a group's visible children with theirs) can
/// be non-transparent, or `None` when it may draw anywhere (a surface with an opaque default
/// pixel). Outside it, compositing the layer leaves the backdrop unchanged in every blend mode.
/// Adjustment layers count as empty: they only change pixels already there (which is what an
/// isolated group needs; see [`change_bounds`] for the document-level question).
pub fn composite_bounds(layer: &Layer, canvas: Rect) -> Option<Rect> {
    if !transparent_outside(layer) {
        return None;
    }
    let own = match &layer.content {
        LayerContent::Group(g) if g.artboard.is_none() => {
            let mut acc = frame_stroke_bounds(layer, canvas);
            for c in g.children.iter().filter(|c| c.visible) {
                let b = composite_bounds(c, canvas)?;
                if !b.is_empty() {
                    acc = if acc.is_empty() { b } else { acc.union(&b) };
                }
            }
            acc
        }
        LayerContent::Adjustment(_) => Rect::EMPTY,
        _ => layer_bounds(layer, canvas),
    };
    if own.is_empty() {
        return Some(Rect::EMPTY);
    }
    let m = if effects::has_effects(layer) { effects::margin(layer) } else { 0 };
    Some(own.inflate(m).intersect(&canvas))
}

/// The document pixels that showing, hiding, moving or restyling `layer` can change, or `None`
/// for anywhere: an adjustment layer (and a pass-through group holding one) reaches everything
/// beneath it. Clipped layers above stay within their base's bounds, so they are covered too;
/// effects of groups around the layer can reach further (callers grow the rect by that reach).
pub fn change_bounds(layer: &Layer, canvas: Rect) -> Option<Rect> {
    fn reaches_below(l: &Layer) -> bool {
        match &l.content {
            // Clipped, it changes only its base's pixels.
            LayerContent::Adjustment(_) => !l.clipped,
            LayerContent::Group(g) if l.blend == BlendMode::PassThrough => g.children.iter().any(reaches_below),
            _ => false,
        }
    }
    if matches!(layer.content, LayerContent::Adjustment(_)) || reaches_below(layer) {
        return None;
    }
    composite_bounds(layer, canvas)
}

/// Whether the layer's content is transparent outside its bounds (every surface it draws from
/// has a transparent default pixel), so its effects can't change pixels beyond its bounds grown
/// by their reach.
pub fn transparent_outside(layer: &Layer) -> bool {
    match &layer.content {
        LayerContent::Group(g) => g.children.iter().filter(|c| c.visible).all(transparent_outside),
        // Fill layers cover the canvas (their bounds); adjustments draw nothing of their own.
        LayerContent::Fill(_) | LayerContent::Adjustment(_) => true,
        _ => layer.surface().is_none_or(|s| s.format().alpha && s.default_pixel().last().is_some_and(|a| *a <= 0.0)),
    }
}

/// Whether `layer` replaces everything beneath it in its stack: a visible, unclipped fill layer
/// in Normal mode at full opacity and fill, without masks, effects, channel restrictions or Blend
/// If, whose fill is opaque everywhere (a solid colour, or a gradient whose colour and opacity
/// stops are all opaque). Normal blending at alpha 1 returns the layer's colour exactly, so the
/// layers below can be skipped (the live Gradient tool's preview recomposites the whole canvas on
/// every pointer move).
pub fn occludes_below(layer: &Layer, mode: photosplice_color::ColorMode) -> bool {
    let LayerContent::Fill(f) = &layer.content else { return false };
    let opaque = match f {
        Fill::Solid(c) => c.alpha >= 1.0,
        Fill::Gradient { stops, opacity_stops, .. } => {
            !stops.is_empty() && stops.iter().all(|(_, c)| c.alpha >= 1.0) && opacity_stops.iter().all(|(_, o)| *o >= 1.0)
        }
        Fill::Pattern { .. } => false,
    };
    // A cached render in use (a PSD's stored fill pixels) may not be opaque.
    let cached = layer.fill_cache.as_ref().is_some_and(|c| c.fill == *f);
    opaque
        && !cached
        && layer.visible
        && !layer.clipped
        && layer.blend == photosplice_color::BlendMode::Normal
        && layer.opacity >= 1.0
        && layer.fill_opacity >= 1.0
        && !layer.mask.as_ref().is_some_and(|m| m.enabled)
        && !layer.vector_mask.as_ref().is_some_and(|m| m.enabled)
        && !effects::has_effects(layer)
        && layer.excluded_channels == 0
        && !blend_if_active(layer, mode)
}

/// Whether Blending Options › Blend If changes how `layer` composites in a `mode` document on
/// this (screen colour) compositor. RGB documents test Gray and R, G, B; Lab documents their
/// stored L, a, b; grayscale (and duotone) documents their one channel. CMYK documents apply it
/// on their inks (`cmyk`); other modes keep the setting without applying it.
pub fn blend_if_active(layer: &Layer, mode: photosplice_color::ColorMode) -> bool {
    use photosplice_color::ColorMode as M;
    matches!(mode, M::Rgb | M::Lab | M::Grayscale | M::Duotone) && !layer.blend_if.is_default()
}

/// How much of a pixel shows through `layer`'s Blend If ranges, given the layer's own colour
/// (`this`, `None` where the layer has no content of its own there) and the colour beneath it
/// (`under`, `None` where nothing is beneath), as screen colour ([`blend_if_weight_levels`]).
fn blend_if_weight(layer: &Layer, cx: &Ctx, this: Option<[f32; 4]>, under: Option<[f32; 4]>) -> f32 {
    let levels = |p: [f32; 4]| -> [f32; 4] {
        if cx.mode == photosplice_color::ColorMode::Lab {
            // The stored L, a, b; an 8-bit document holds whole levels.
            let n = adjust::lab_norm([p[0], p[1], p[2]]);
            let v = n.map(|x| (x * 255.0).clamp(0.0, 255.0));
            let v = if cx.depth == photosplice_color::SampleType::U8 { v.map(f32::round) } else { v };
            [v[0], v[1], v[2], 0.0]
        } else {
            [blend_if_level(p[0]), blend_if_level(p[1]), blend_if_level(p[2]), 0.0]
        }
    };
    blend_if_weight_levels(&layer.blend_if, cx.mode, blend_if_step(cx.depth), this.map(levels), under.map(levels))
}

/// Blend If's weight from the channel levels (0..=255, as the document stores them) of the
/// layer's own colour and of the colour beneath it. Every range multiplies in, each widened by
/// the document's value `step` ([`blend_if_step`]). RGB and Lab test Gray ([`blend_if_gray`] of
/// their three channels: Reference weighs L, a, b as R, G, B) and each channel; CMYK tests Gray
/// ([`blend_if_cmyk_gray`]) and C, M, Y, K, all on stored values (255 = no ink); one-channel
/// modes their channel.
pub(crate) fn blend_if_weight_levels(bi: &photosplice_doc::BlendIf, mode: photosplice_color::ColorMode, step: f32, this: Option<[f32; 4]>, under: Option<[f32; 4]>) -> f32 {
    use photosplice_color::ColorMode as M;
    let mut k = 1.0;
    for (side, px) in [this, under].into_iter().enumerate() {
        let Some(v) = px else { continue };
        let channels = match mode {
            M::Rgb | M::Lab => {
                k *= bi.get(0)[side].weight_at(blend_if_gray(v[0], v[1], v[2]), step);
                3
            }
            M::Cmyk => {
                k *= bi.get(0)[side].weight_at(blend_if_cmyk_gray(v), step);
                4
            }
            // One channel: the PSD spec marks the composite-gray entry irrelevant here, so the
            // channel's own entry carries the setting; both are honoured.
            _ => {
                k *= bi.get(0)[side].weight_at(v[0], step);
                1
            }
        };
        for (c, x) in v.iter().take(channels).enumerate() {
            k *= bi.get(c + 1)[side].weight_at(*x, step);
        }
        if k <= 0.0 {
            return 0.0;
        }
    }
    k
}

/// The document's smallest value step on Blend If's 0..=255 scale ([`BlendRange::weight_at`]):
/// a level for 8-bit, Reference's 16-bit step (1/32768) for 16-bit, none for 32-bit.
///
/// [`BlendRange::weight_at`]: photosplice_doc::BlendRange::weight_at
pub fn blend_if_step(depth: photosplice_color::SampleType) -> f32 {
    use photosplice_color::SampleType as S;
    match depth {
        S::U8 => 1.0,
        S::U16 => 255.0 / 32768.0,
        _ => 0.0,
    }
}

/// A channel value on Blend If's 0..=255 scale. Reference compares Blend If at its 16-bit
/// precision (0..=32768): a cutoff at level `c` falls on the step `round(c · 32768 / 255)`, and a
/// value on that step is exactly level `c`, inside both a black point and a white point there
/// (RGB16 32895 is step 16448, level 128's, so it passes a hard black point at 128; read as
/// 127.996 it didn't). Every 8-bit level is on its own step, which also absorbs compositing's few
/// millionths of drift (a level-20 backdrop at partial alpha reads 19.999998). The GPU compositor
/// (`compose.wgsl` `blend_if_weight`) snaps alike.
pub(crate) fn blend_if_level(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    let v = x * 255.0;
    let level = v.round();
    if (x * 32768.0).round() == (level * 32768.0 / 255.0).round() { level } else { v }
}

/// Blend If's Gray from channel levels: Reference's 30 % R + 59 % G + 11 % B on its 16-bit
/// scale, weights 9830 + 19334 + 3604 = 32768, rounded to a whole level. Measured on 389 803
/// colours against hard thresholds (no misses): ties at half a level go by the weights' rounding,
/// up when 11 G > 5 R + 6 B ((216, 230, 0) is 201, (120, 129, 149) 128), and pure red passes a
/// black point at 20 from 66, pure blue at 28 from 251. Levels between whole ones (deeper
/// documents) keep the unrounded weighting.
fn blend_if_gray(r: f32, g: f32, b: f32) -> f32 {
    if [r, g, b].iter().all(|c| c.fract() == 0.0) {
        let sum = 9830 * r as u32 + 19334 * g as u32 + 3604 * b as u32;
        ((sum + 16384) >> 15) as f32
    } else {
        (9830.0 * r + 19334.0 * g + 3604.0 * b) / 32768.0
    }
}

/// Blend If's Gray in a CMYK document from stored levels (255 = no ink): the Gray of C, M, Y
/// ([`blend_if_gray`]) scaled by K, rounded to a level. Measured on 327 680 colours against hard
/// thresholds, no misses (K alone gives its stored value; cyan alone 255 − 0.3 C).
fn blend_if_cmyk_gray(v: [f32; 4]) -> f32 {
    let g = blend_if_gray(v[0], v[1], v[2]);
    if v.iter().all(|c| c.fract() == 0.0) { ((g * v[3] + 127.0) / 255.0).floor() } else { g * v[3] / 255.0 }
}

/// Apply `layer`'s Blend If to a finished composite: `out` (the backdrop with the layer drawn)
/// is mixed back towards `before` (the backdrop without it) where the ranges hide the layer.
/// Mixing premultiplied colour by `k` equals compositing the layer at `k` × its alpha, since
/// every blend mode's source-over result is linear in the source alpha.
fn apply_blend_if(layer: &Layer, before: &Buffer, out: &mut Buffer, cx: &Ctx) {
    // "This Layer" is the layer's own colour. An adjustment layer (no content of its own) is
    // judged by its result at full strength, before Opacity and its mask mix it in, as Reference
    // does (Invert at 40 % over (64, 128, 192) with Red › This Layer black at 150 keeps the
    // effect: Invert's red 191 passes 150).
    let own = if let LayerContent::Adjustment(adj) = &layer.content {
        let mut result = before.clone();
        apply_adjustment(adj, &mut result, cx);
        Some(result)
    } else {
        render_content(layer, out.rect, cx)
    };
    let lab = cx.mode == photosplice_color::ColorMode::Lab;
    for (i, (p, b)) in out.px.iter_mut().zip(&before.px).enumerate() {
        let this = match &own {
            Some(o) => Some(o.px[i]).filter(|q| q[3] > 0.0),
            None => Some(*p),
        };
        let under = Some(*b).filter(|q| q[3] > 0.0);
        let k = blend_if_weight(layer, cx, this, under);
        if k >= 1.0 {
            continue;
        }
        let a = b[3] + (p[3] - b[3]) * k;
        *p = if a <= 0.0 {
            [0.0; 4]
        } else if lab {
            // A Lab document mixes in CIELAB and keeps colours outside sRGB, as its Normal blending.
            let (wa, wb) = (b[3] * (1.0 - k) / a, p[3] * k / a);
            let (lb, lp) = (photosplice_color::convert::srgb_to_lab([b[0], b[1], b[2]]), photosplice_color::convert::srgb_to_lab([p[0], p[1], p[2]]));
            let r = photosplice_color::convert::lab_to_srgb_unclamped(std::array::from_fn(|c| lb[c] * wa + lp[c] * wb));
            [r[0], r[1], r[2], a]
        } else {
            let c = |c: usize| ((b[c] * b[3] + (p[c] * p[3] - b[c] * b[3]) * k) / a).clamp(0.0, 1.0);
            [c(0), c(1), c(2), a]
        };
    }
}

/// An adjustment layer's mix coverage and Fill: below 100% Fill the special eight
/// ([`psblend::fill_is_special`]) blend at Opacity a result pulled toward the mode's neutral
/// colour, as a pixel layer does ([`psblend::blend_rgb_fill`]); every other mode takes Fill as
/// coverage (Reference: a 40% Fill Color Dodge of a constant 0.5 over (64, 128, 192) gives
/// (80, 160, 240), not (90, 179, 217)). The GPU compositor's adjustment mix takes the same pair.
pub fn adjustment_fill(layer: &Layer) -> (f32, f32) {
    if layer.fill_opacity < 1.0 && psblend::fill_is_special(layer.blend) {
        (layer.opacity, layer.fill_opacity)
    } else {
        (layer.opacity * layer.fill_opacity, 1.0)
    }
}

/// A pass-through group below 100% Fill holding only plain blended layers. Reference composites
/// such a group neither isolated nor straight through: each child takes its blend over the
/// running result, mixed with the child laid Normal there by [`passthrough_fill_share`], and the
/// group's opacity × fill then lerps the result over the original backdrop (kits 61 and 62:
/// single children exact in every mode, fill, child fill and group opacity; two children within
/// 4 levels). Groups with adjustments, nested groups, clipping, effects or advanced blending
/// inside or on the group keep the isolated rendering (psd-tools passthrough_fill_adjustment,
/// knockout-deep-passthrough).
pub fn passthrough_fill_mixes(layer: &Layer, clipped: &[Layer], mode: photosplice_color::ColorMode) -> bool {
    let LayerContent::Group(g) = &layer.content else { return false };
    layer.blend == BlendMode::PassThrough
        && layer.fill_opacity < 1.0
        && g.artboard.is_none()
        && !effects::has_effects(layer)
        && !blend_if_active(layer, mode)
        && !advanced_active(layer, clipped)
        && !clipped.iter().any(|c| c.visible)
        && g.children.iter().filter(|c| c.visible).all(|c| {
            !c.clipped && !advanced_active(c, &[]) && !effects::has_effects(c) && !matches!(c.content, LayerContent::Group(_) | LayerContent::Adjustment(_))
        })
}

/// The modes whose child in a [`passthrough_fill_mixes`] group takes its blend alone: the
/// special eight ([`psblend::fill_is_special`]) and Dissolve.
pub fn passthrough_fill_plain(mode: BlendMode) -> bool {
    psblend::fill_is_special(mode) || mode == BlendMode::Dissolve
}

/// How much of a child laid Normal joins its blend in a [`passthrough_fill_mixes`] group, given
/// the group's isolated alpha with that child: (1 − a) / (2 − a), whatever the Fill (Reference: a
/// lone Multiply child at alpha a gives this share at Fill 25, 47 and 75%).
pub fn passthrough_fill_share(iso_alpha: f32) -> f32 {
    let a = iso_alpha.clamp(0.0, 1.0);
    (1.0 - a) / (2.0 - a)
}

/// Composite `layer` (plus its clipping group) onto `backdrop`, honouring its channel restrictions
/// and Blend If.
fn composite_layer(layer: &Layer, clipped: &[Layer], backdrop: &mut Buffer, cx: &Ctx) {
    let w = channel_weights(layer, cx.mode);
    let blend_if = blend_if_active(layer, cx.mode);
    let before = (w.is_some() || blend_if).then(|| backdrop.clone());
    composite_layer_any(layer, clipped, backdrop, cx);
    if let Some(before) = &before {
        if let Some(w) = w {
            restore_channels(backdrop, before, w);
        }
        if blend_if {
            apply_blend_if(layer, before, backdrop, cx);
        }
    }
}

fn composite_layer_any(layer: &Layer, clipped: &[Layer], backdrop: &mut Buffer, cx: &Ctx) {
    if let LayerContent::Group(g) = &layer.content
        && let Some(ab) = &g.artboard
    {
        composite_artboard(layer, ab, clipped, backdrop, cx);
        return;
    }
    composite_layer_plain(layer, clipped, backdrop, cx);
}

/// An artboard: its background and the group, composited only inside the board (contents and
/// effects outside it are clipped away; the backdrop there is untouched).
fn composite_artboard(layer: &Layer, ab: &photosplice_doc::Artboard, clipped: &[Layer], backdrop: &mut Buffer, cx: &Ctx) {
    let board = ab.rect.intersect(&backdrop.rect);
    if board.is_empty() {
        return;
    }
    let (bw, w) = (board.width() as usize, backdrop.rect.width() as usize);
    let row0 = |y: i32| (y - backdrop.rect.y0) as usize * w + (board.x0 - backdrop.rect.x0) as usize;
    let mut sub = Buffer::transparent(board);
    for y in board.y0..board.y1 {
        let o = row0(y);
        let so = (y - board.y0) as usize * bw;
        sub.px[so..so + bw].copy_from_slice(&backdrop.px[o..o + bw]);
    }
    if let Some(bg) = ab.background.rgba() {
        blend_into(&mut sub, &Buffer::filled(board, bg), BlendMode::Normal, 1.0);
    }
    composite_layer_plain(layer, clipped, &mut sub, cx);
    for y in board.y0..board.y1 {
        let o = row0(y);
        let so = (y - board.y0) as usize * bw;
        backdrop.px[o..o + bw].copy_from_slice(&sub.px[so..so + bw]);
    }
}

fn composite_layer_plain(layer: &Layer, clipped: &[Layer], backdrop: &mut Buffer, cx: &Ctx) {
    let rect = backdrop.rect;
    // A TSL-off stroke base that is transparent here can still have visible clipped siblings;
    // keep the full clipping path for it instead of the stroke-bounds shortcut. Other bases keep
    // the usual skip (their clipped layers vanish with them).
    if (clipped.is_empty() || shapeless_stroke_bounds(layer).is_none()) && empty_in(layer, rect) {
        return;
    }
    let opacity = layer.opacity * layer.fill_opacity;

    if let LayerContent::Group(g) = &layer.content
        && passthrough_fill_mixes(layer, clipped, cx.mode)
    {
        let before = backdrop.clone();
        let mut m = backdrop.clone();
        let mut iso_a = vec![0.0f32; m.px.len()];
        for c in g.children.iter().filter(|c| c.visible) {
            let mut p = m.clone();
            composite_layer(c, &[], &mut p, cx);
            // The child alone: its content with its masks, at its opacity × fill.
            let mut alone = render_content(c, rect, cx).unwrap_or_else(|| Buffer::transparent(rect));
            for p in &mut alone.px {
                p[3] *= c.opacity * c.fill_opacity;
            }
            let shares = !passthrough_fill_plain(c.blend);
            for (((mp, pp), sp), ia) in m.px.iter_mut().zip(&p.px).zip(&alone.px).zip(iso_a.iter_mut()) {
                *ia = *ia + sp[3] - *ia * sp[3];
                let w = if shares { passthrough_fill_share(*ia) } else { 0.0 };
                // The child laid Normal over the running result, premultiplied.
                let n = [0, 1, 2].map(|k| sp[k] * sp[3] + mp[k] * mp[3] * (1.0 - sp[3]));
                let na = sp[3] + mp[3] * (1.0 - sp[3]);
                let a = pp[3] * (1.0 - w) + na * w;
                *mp = if a > 0.0 {
                    let c = |k: usize| (pp[k] * pp[3] * (1.0 - w) + n[k] * w) / a;
                    [c(0), c(1), c(2), a]
                } else {
                    [0.0; 4]
                };
            }
        }
        let mv = mask_vals(layer, rect, cx);
        for (i, (p, (a, b))) in backdrop.px.iter_mut().zip(before.px.iter().zip(&m.px)).enumerate() {
            let k = opacity * mask_k(&mv, i);
            let (wa, wb) = (a[3] * (1.0 - k), b[3] * k);
            let alpha = wa + wb;
            *p = if alpha > 0.0 {
                let c = |c: usize| (a[c] * wa + b[c] * wb) / alpha;
                [c(0), c(1), c(2), alpha]
            } else {
                [0.0; 4]
            };
        }
        return;
    }

    // Pass-through groups composite their children straight into the backdrop. Below 100% fill
    // one not mixed above (passthrough_fill_mixes) renders isolated, like Normal, as Reference
    // does: an adjustment inside no longer reaches the layers beneath (psd-tools
    // passthrough_fill_adjustment).
    // A group with Blend If renders isolated too: an adjustment inside it no longer changes the
    // layers beneath (Reference: (64, 128, 192) under such a group holding an Invert, with Red ›
    // Underlying Layer white at 110, stays (64, 128, 192)).
    if let LayerContent::Group(g) = &layer.content
        && layer.blend == BlendMode::PassThrough
        && layer.fill_opacity >= 1.0
        && !effects::has_effects(layer)
        && !blend_if_active(layer, cx.mode)
    {
        let needs_mix = opacity < 1.0 || layer.mask.is_some() || layer.vector_mask.is_some();
        let has_clipped = clipped.iter().any(|c| c.visible);
        // Children can draw directly unless mixing or clipping needs the original backdrop.
        let before = (needs_mix || has_clipped).then(|| backdrop.clone());
        // A pass-through group: shallow knockouts inside reach its starting backdrop, deep
        // ones go on through it.
        let ko = knockout::enter(backdrop, false);
        composite_stack(&g.children, backdrop, cx);
        if ko {
            knockout::leave();
        }
        // A pass-through group that layers are clipped to keeps blending through, but its
        // adjustment layers change only the group's own content, not the layers beneath
        // (psd-tools passthrough_clipping_mask_adjustment: an Exposure alone in such a group
        // changes nothing; passthrough_clipping_mask_blendmode: blend modes still reach below).
        if has_clipped
            && g.children.iter().any(|c| c.visible && matches!(c.content, LayerContent::Adjustment(_)))
            && let (Some(before), Some(iso)) = (&before, render_content(layer, rect, cx))
        {
            let plain: Vec<Layer> = g.children.iter().filter(|c| !matches!(c.content, LayerContent::Adjustment(_))).cloned().collect();
            let mut unadjusted = before.clone();
            composite_stack(&plain, &mut unadjusted, cx);
            for ((p, u), c) in backdrop.px.iter_mut().zip(&unadjusted.px).zip(&iso.px) {
                *p = knockout::mix(*u, *p, c[3]);
            }
        }
        if needs_mix && let Some(before) = &before {
            let mv = mask_vals(layer, rect, cx);
            for (i, (p, a)) in backdrop.px.iter_mut().zip(&before.px).enumerate() {
                let k = opacity * mask_k(&mv, i);
                let b = *p;
                // Coverage mixes premultiplied colour; the stored buffer remains straight alpha.
                let wa = a[3] * (1.0 - k);
                let wb = b[3] * k;
                let alpha = wa + wb;
                *p = if alpha > 0.0 {
                    let c = |c: usize| (a[c] * wa + b[c] * wb) / alpha;
                    [c(0), c(1), c(2), alpha]
                } else {
                    [0.0; 4]
                };
            }
        }
        // A Frame's stroke over the frame's content, at the group's opacity.
        if let Some(stroke) = shape_split::frame_stroke(layer, cx.canvas, cx.depth, shape_patterns(cx, layer)) {
            blend_into(backdrop, &surface_to_buffer(&stroke, rect), BlendMode::Normal, opacity);
        }
        // Layers clipped to a pass-through group sit atop the group's
        // isolated rendering; their effect (isolated result with vs. without
        // them, each placed over the original backdrop) is added to the
        // pass-through result. Exact when the children blend Normal, close
        // otherwise (matches psd-tools clipping-mask3/4/5).
        if has_clipped && let (Some(before), Some(iso)) = (before, render_content(layer, rect, cx)) {
            let mut clipped_iso = iso.clone();
            for c in clipped.iter().filter(|c| c.visible) {
                composite_atop(c, &mut clipped_iso, cx);
            }
            let mut without = before.clone();
            blend_into(&mut without, &iso, BlendMode::Normal, opacity);
            let mut with = before;
            blend_into(&mut with, &clipped_iso, BlendMode::Normal, opacity);
            for ((p, w), wo) in backdrop.px.iter_mut().zip(&with.px).zip(&without.px) {
                // Work premultiplied so transparent areas stay consistent.
                let pa = p[3];
                let mut pm = [p[0] * pa, p[1] * pa, p[2] * pa, pa];
                for c in 0..3 {
                    pm[c] += w[c] * w[3] - wo[c] * wo[3];
                }
                pm[3] += w[3] - wo[3];
                let a = pm[3].clamp(0.0, 1.0);
                *p = if a > 0.0 { [(pm[0] / a).clamp(0.0, 1.0), (pm[1] / a).clamp(0.0, 1.0), (pm[2] / a).clamp(0.0, 1.0), a] } else { [0.0; 4] };
            }
        }
        return;
    }

    // Adjustment layers transform the backdrop, then blend the result back in.
    if let LayerContent::Adjustment(adj) = &layer.content {
        let mut adjusted = backdrop.clone();
        apply_adjustment(adj, &mut adjusted, cx);
        // Clipped layers onto an adjustment are uncommon; they composite atop the adjusted result.
        for c in clipped.iter().filter(|c| c.visible) {
            composite_atop(c, &mut adjusted, cx);
        }
        let mv = mask_vals(layer, rect, cx);
        let (opacity, fill) = adjustment_fill(layer);
        for y in rect.y0..rect.y1 {
            for x in rect.x0..rect.x1 {
                let i = ((y - rect.y0) as usize) * rect.width() as usize + (x - rect.x0) as usize;
                let k = opacity * mask_k(&mv, i);
                if k <= 0.0 {
                    continue;
                }
                // Only `adjusted` has changed; this pixel's original backdrop is still in place.
                let b = backdrop.px[i];
                let a = adjusted.px[i];
                if layer.blend == BlendMode::Dissolve {
                    // An adjustment has no source alpha of its own: its coverage (opacity and
                    // mask) picks the adjusted pixel or the backdrop, not a continuous mix.
                    if dissolve_noise(x, y) < k {
                        backdrop.px[i] = [a[0], a[1], a[2], b[3]];
                    }
                    continue;
                }
                let blended = blend::blend_rgb_fill(layer.blend, [b[0], b[1], b[2]], [a[0], a[1], a[2]], fill);
                backdrop.px[i] = [b[0] + (blended[0] - b[0]) * k, b[1] + (blended[1] - b[1]) * k, b[2] + (blended[2] - b[2]) * k, b[3]];
            }
        }
        return;
    }

    // Layer / Vector Mask Hides Effects: the layer and its effects as if unmasked, then hidden
    // by the masks (Photoshop reference temp/ps-ref mask-hides-effects: the stroke and shadow
    // go round the whole square and are cut where the mask hides it).
    if let Some(u) = effects_unmasked(layer) {
        let hide = effects_hiding_mask(layer, rect, cx);
        let before = backdrop.px.clone();
        composite_layer_plain(&u, clipped, backdrop, cx);
        for ((p, b), h) in backdrop.px.iter_mut().zip(&before).zip(&hide) {
            *p = knockout::mix(*b, *p, *h);
        }
        return;
    }
    if effects::has_effects(layer) {
        // Neighbourhoods are already captured by the full-region effect maps;
        // content and effect application only need the output rectangle.
        // A stroked shape's vector stroke stays above its clipped layers and interior effects.
        let (mut content, vstroke) = match split_parts(layer, rect, cx) {
            Some((fill, stroke, mask)) => (fill, Some((stroke, mask))),
            None => {
                let Some(content) = render_content(layer, rect, cx) else { return };
                (content, None)
            }
        };
        // Clipped layers take the base's shape, not its fill (see the plain layers below): with
        // a faded base or Blend Clipped Layers as Group off they composite after the layer and
        // its effects, inside its shape (psd-tools advanced-blending).
        let clip: Vec<&Layer> = clipped.iter().filter(|c| c.visible).collect();
        let separate = !clip.is_empty() && (layer.fill_opacity < 1.0 || !layer.blend_clipped);
        if !separate {
            for c in &clip {
                composite_atop(c, &mut content, cx);
            }
        }
        let vstroke = vstroke.as_ref().map(|(s, m)| effects::VectorStroke { stroke: s, mask: m.as_deref() });
        let maps = effect_maps_in(layer, rect, cx);
        effects::composite_with_effects_prepared(
            layer,
            &content,
            backdrop,
            &maps,
            effect_frame(layer, cx.canvas),
            cx.canvas,
            cx.patterns,
            vstroke,
        );
        if separate {
            let shape: Vec<f32> = content.px.iter().map(|p| p[3]).collect();
            clip_into(&clip, backdrop, &shape, layer.opacity, cx);
        }
        return;
    }
    // A knockout keeps its own path below (the stroke then fades with Fill, unmeasured).
    let split_fill = split_layer_fill(layer) && layer.knockout == photosplice_doc::Knockout::None;
    if (split_fill || clipped.iter().any(|c| c.visible))
        && let Some((mut content, stroke, mask)) = split_parts(layer, rect, cx)
    {
        for c in clipped.iter().filter(|c| c.visible) {
            composite_atop(c, &mut content, cx);
        }
        merge_shape_stroke(&mut content, &stroke, &mask, if split_fill { layer.fill_opacity } else { 1.0 });
        if split_fill {
            // Fill has faded the interior alone; the stroke keeps the layer's full strength.
            blend_into(backdrop, &content, layer.blend, layer.opacity);
        } else {
            blend_layer_into(backdrop, &content, layer, cx, 1.0);
        }
        return;
    }
    let Some(mut content) = render_content(layer, rect, cx) else { return };
    let clip: Vec<&Layer> = clipped.iter().filter(|c| c.visible).collect();
    // Clipped layers take the base's shape, not its fill: when the fill fades the base, or they
    // blend on their own (Blend Clipped Layers as Group off), each is composited normally and
    // kept inside the shape (psd-tools advanced-blending).
    let separate = !clip.is_empty() && (layer.fill_opacity < 1.0 || !layer.blend_clipped);
    if !separate {
        for c in &clip {
            composite_atop(c, &mut content, cx);
        }
    }
    // Knockout: the layer's shape (its alpha, at the layer's opacity) first replaces the
    // backdrop with what it knocks out to; the content then lands there at its fill opacity.
    if layer.knockout != photosplice_doc::Knockout::None
        && let Some(kb) = knockout::backdrop(layer.knockout, rect)
    {
        if !separate {
            // The content in full (its colour where it has any alpha) at its fill over what it
            // knocks out to, coming in by its alpha × opacity once: Reference keeps an
            // anti-aliased edge over a layer it knocks out opaque (psd-tools
            // knockout-isolated-groups: a 55 % edge pixel of a grey ellipse over another stays
            // grey; replacing by the alpha, then laying the content at that alpha again, let
            // 30 % of the layer beneath the group through).
            let full = Buffer { rect, px: content.px.iter().map(|p| [p[0], p[1], p[2], if p[3] > 0.0 { 1.0 } else { 0.0 }]).collect() };
            let mut x = kb;
            blend_into_fill(&mut x, &full, layer.blend, 1.0, layer.fill_opacity, text_gamma(layer));
            for ((b, c), k) in backdrop.px.iter_mut().zip(&content.px).zip(&x.px) {
                *b = knockout::mix(*b, *k, c[3] * layer.opacity);
            }
            return;
        }
        for ((b, c), k) in backdrop.px.iter_mut().zip(&content.px).zip(&kb.px) {
            *b = knockout::mix(*b, *k, c[3] * layer.opacity);
        }
    }
    if separate {
        let shape: Vec<f32> = content.px.iter().map(|p| p[3]).collect();
        if layer.blend_clipped {
            // The clipping group: the base at its fill, the clipped layers in its shape, then
            // all of it in the base's mode at the base's opacity.
            let mut group = Buffer::transparent(rect);
            blend_into_g(&mut group, &content, BlendMode::Normal, layer.fill_opacity, text_gamma(layer));
            clip_into(&clip, &mut group, &shape, 1.0, cx);
            blend_into(backdrop, &group, layer.blend, layer.opacity);
        } else {
            // Blend Clipped Layers as Group off: inside the shape the base blends at full
            // strength (at its fill), each clipped layer over it in its own mode, and the result
            // comes in by the base's alpha × opacity (Reference kit 31 clip-nogroup: an Overlay
            // layer clipped to a 50 %-alpha Multiply base is (94, 114, 62); fading each layer by
            // the alpha on its own gave (99, 133, 47)).
            let mut full = backdrop.clone();
            let opaque = Buffer { rect, px: content.px.iter().map(|p| [p[0], p[1], p[2], if p[3] > 0.0 { 1.0 } else { 0.0 }]).collect() };
            blend_into_g(&mut full, &opaque, layer.blend, layer.fill_opacity, text_gamma(layer));
            for c in &clip {
                composite_layer(c, &[], &mut full, cx);
            }
            for ((b, f), s) in backdrop.px.iter_mut().zip(&full.px).zip(&shape) {
                *b = knockout::mix(*b, *f, s * layer.opacity);
            }
        }
        return;
    }
    blend_layer_into(backdrop, &content, layer, cx, text_gamma(layer));
}


/// Composites each clipped layer onto `buf` as a layer of its own, then keeps its change only
/// inside the base's `shape` (alpha per pixel, times `k`).
fn clip_into(clipped: &[&Layer], buf: &mut Buffer, shape: &[f32], k: f32, cx: &Ctx) {
    for c in clipped {
        let before = buf.px.clone();
        composite_layer(c, &[], buf, cx);
        for ((p, b), s) in buf.px.iter_mut().zip(&before).zip(shape) {
            *p = knockout::mix(*b, *p, s * k);
        }
    }
}

/// The coverage-mixing gamma of a layer: the text blending gamma
/// ([`psblend::set_text_gamma`], Reference's default 1.45) for type layers, else 1. Type
/// anti-aliased the Windows way (grey or LCD) mixes plainly: Reference kit aa-modes (one type
/// layer set to every mode by Reference itself) matches its own composite exactly with the gamma
/// in the five other modes, and in Windows mode only without it (921 pixels off with it);
/// Windows LCD's stored pixels composite plainly too where Reference can't draw the font again
/// (psd-tools masks.psd: 30 pixels off against 2879 with the gamma).
pub fn text_gamma(layer: &Layer) -> f32 {
    use photosplice_doc::text::AntiAlias;
    match &layer.content {
        LayerContent::Text(t) if !matches!(t.antialias, AntiAlias::Windows | AntiAlias::WindowsLcd) => psblend::text_gamma(),
        _ => 1.0,
    }
}

/// Whether a stroked shape layer's Fill fades its interior alone: Reference keeps the vector
/// stroke at full strength whatever the layer's Fill, which scales only the fill (Reference 2022,
/// RGB and CMYK, Inside and Outside strokes, clipped too: at Fill 0 the stroke is solid and the
/// interior shows the backdrop; Opacity scales both). Partial Fill in the special eight
/// ([`psblend::fill_is_special`]) stays inside their blend.
pub fn split_layer_fill(layer: &Layer) -> bool {
    layer.fill_opacity < 1.0
        && (layer.fill_opacity <= 0.0 || !psblend::fill_is_special(layer.blend))
        && matches!(&layer.content, LayerContent::Shape(s) if s.stroke.is_some())
}

/// A stroked shape's (clipped) fill faded by `fill`, its vector stroke over it, then the masks
/// over both. A stroked shape with visible clipped layers draws the stroke above them (see
/// [`split_parts`]).
fn merge_shape_stroke(content: &mut Buffer, stroke: &Buffer, mask: &Option<Vec<f32>>, fill: f32) {
    for (i, (p, s)) in content.px.iter_mut().zip(&stroke.px).enumerate() {
        p[3] *= fill;
        *p = psblend::composite(BlendMode::Normal, *p, *s, 1.0);
        p[3] *= mask_k(mask, i);
    }
}

/// A stroked shape layer's (fill, vector stroke, mask values) over `rect`; `None` for other
/// layers. Fill and stroke are unmasked: the mask applies to them together. Layer effects paint
/// the fill's interior effects beneath the vector stroke (psd-tools stroke-composite: a colour
/// overlay leaves the stroke, the stroke effect covers it).
fn split_parts(layer: &Layer, rect: Rect, cx: &Ctx) -> Option<(Buffer, Buffer, Option<Vec<f32>>)> {
    let LayerContent::Shape(sh) = &layer.content else { return None };
    sh.stroke.as_ref()?;
    let (fs, ss) = shape_split::split(sh, cx.canvas, cx.depth, shape_patterns(cx, layer))?;
    Some((surface_to_buffer(&fs, rect), surface_to_buffer(&ss, rect), mask_vals(layer, rect, cx)))
}

/// The patterns `layer`'s shape paint samples in this render (see [`shape_paint`]).
fn shape_patterns<'a>(cx: &Ctx<'a>, layer: &Layer) -> shape_paint::ShapePatterns<'a> {
    shape_paint::ShapePatterns { patterns: cx.patterns.source(), mode: cx.mode, reference: layer.effects.reference }
}

// ---------------------------------------------------------------------------------------------
// Layer-effect map cache

/// Order-independent identity of a layer's pixels, masks, effects, Advanced Blending and Blend If
/// and (for groups) children.
/// Pixels are identified by their copy-on-write tile pointers. `pin` sees every tile hashed: a
/// cache entry keeps a [`std::sync::Weak`] to each, which reserves the tile's address (so no
/// other tile can reuse it and match the key) without keeping its pixels alive (#4530).
fn layer_identity(layer: &Layer, h: &mut std::collections::hash_map::DefaultHasher, pin: &mut dyn FnMut(&std::sync::Arc<photosplice_raster::Tile>)) {
    use std::hash::{Hash, Hasher};
    fn surface_fp(s: &Surface, pin: &mut dyn FnMut(&std::sync::Arc<photosplice_raster::Tile>)) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.format().hash(&mut h);
        // Missing tiles read the default pixel, so tile identity alone is not pixel identity.
        for sample in s.default_pixel() {
            sample.to_bits().hash(&mut h);
        }
        let tiles = s.tiles().fold(s.tile_count() as u64, |acc, (c, t)| {
            pin(t);
            let mut x = (std::sync::Arc::as_ptr(t) as usize as u64) ^ ((c.tx as u64) << 40) ^ ((c.ty as u32 as u64) << 8);
            x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            acc.wrapping_add(x ^ (x >> 29))
        });
        tiles.hash(&mut h);
        h.finish()
    }
    layer.id.0.hash(h);
    // What the maps depend on: `fill_opacity` shades them; layer `opacity` is applied when the
    // maps are composited and `visible` only skips the lookup entirely, so neither belongs in
    // the key (an opacity drag must not rebuild shadows over the whole layer; the GPU's
    // `fx::shape_key` keeps them out for the same reason).
    layer.fill_opacity.to_bits().hash(h);
    match &layer.content {
        LayerContent::Group(g) => {
            for c in &g.children {
                // A styled group's maps come from its children's composite, so how each child
                // composites (unlike the group's own visibility and opacity) shapes them.
                (c.visible, c.opacity.to_bits(), c.clipped).hash(h);
                format!("{:?}", c.blend).hash(h);
                layer_identity(c, h, pin);
            }
            format!("{:?}{:?}", g.artboard, g.frame_stroke).hash(h);
        }
        LayerContent::Fill(f) => {
            format!("{f:?}").hash(h);
            // The cached pixels are what shapes the maps while they match the fill: a
            // pixel-only rewrite of the cache (Image › Transform, crop) leaves `f` alone, and
            // the stale maps would keep shadowing the pre-rewrite shape.
            if let Some(c) = &layer.fill_cache
                && c.fill == *f
            {
                surface_fp(&c.surface, pin).hash(h);
            }
        }
        LayerContent::Adjustment(a) => format!("{a:?}").hash(h),
        _ => layer.surface().map_or(0, |s| surface_fp(s, pin)).hash(h),
    }
    if let Some(m) = &layer.mask {
        (surface_fp(&m.surface, pin), m.enabled, m.density.to_bits(), m.feather.to_bits()).hash(h);
    }
    if let Some(vm) = &layer.vector_mask {
        format!("{vm:?}").hash(h);
    }
    format!("{:?}", layer.effects).hash(h);
    // Transparency Shapes Layer picks the shape (content or the whole layer); a group child's
    // Blend If and knockout change the composite a styled group's shape comes from.
    layer.advanced().hash(h);
    layer.blend_if.hash(h);
    h.write_u8(0xfe);
}

struct FxEntry {
    maps: std::sync::Arc<effects::FxMaps>,
    /// The tiles the key identifies (see [`layer_identity`]): their addresses, not their pixels.
    _pin: Vec<std::sync::Weak<photosplice_raster::Tile>>,
    bytes: usize,
}

/// Global cache of effect maps (bounded by bytes), one slot per layer state. Slots are filled
/// with `set`, never `get_or_init`: nothing may block on a build (see `cached_effect_maps`).
type FxSlot = std::sync::Arc<std::sync::OnceLock<FxEntry>>;
struct FxCache {
    map: std::collections::HashMap<u64, FxSlot>,
    order: std::collections::VecDeque<u64>,
    bytes: usize,
}

/// Default effect-cache budget (Preferences › Performance can change it).
pub const DEFAULT_FX_CACHE_BUDGET: usize = 768 << 20;
static FX_CACHE_BUDGET: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(DEFAULT_FX_CACHE_BUDGET);

/// Set the memory budget (bytes) of the layer-effect map cache; entries over it are evicted
/// oldest-first on the next build.
pub fn set_effect_cache_budget(bytes: usize) {
    FX_CACHE_BUDGET.store(bytes.max(1 << 20), std::sync::atomic::Ordering::Relaxed);
}

/// The current effect-cache budget in bytes.
pub fn effect_cache_budget() -> usize {
    FX_CACHE_BUDGET.load(std::sync::atomic::Ordering::Relaxed)
}

/// Bytes currently held by the effect-map cache.
pub fn effect_cache_bytes() -> usize {
    fx_cache().lock().unwrap_or_else(|e| e.into_inner()).bytes
}

/// Drop every cached effect map (Edit › Purge › All). Returns the bytes released.
pub fn purge_effect_cache() -> usize {
    let mut c = fx_cache().lock().unwrap_or_else(|e| e.into_inner());
    let freed = c.bytes;
    c.map.clear();
    c.order.clear();
    c.bytes = 0;
    freed
}

fn fx_cache() -> &'static std::sync::Mutex<FxCache> {
    static C: std::sync::OnceLock<std::sync::Mutex<FxCache>> = std::sync::OnceLock::new();
    C.get_or_init(|| std::sync::Mutex::new(FxCache { map: Default::default(), order: Default::default(), bytes: 0 }))
}

/// Where `layer`'s effect maps are built (see [`effect_maps_in`]) and whether that is clipped to the
/// rectangle being rendered rather than the whole region.
///
/// Transparency Shapes Layer off makes the region the whole canvas whatever the layer holds: on a
/// 1920 × 103675 webtoon page each such layer's maps took about 2.4 GB, and a render held them for
/// every layer at once (60 GB with 25 stroked type layers, #1909). When its effects are local
/// ([`effects::maps_are_local`]), such a layer's maps are built over the render rectangle padded
/// by twice the effect reach instead, which gives the same pixels there. So are any layer's local
/// maps when the render's whole-region maps wouldn't fit in the effect cache ([`fx_over_budget`]).
/// Only when `rect`, what the caller composites the layer over, lies within the render rectangle:
/// a group's effect shape (or anything else rendering children over a wider area) gets the whole
/// region.
fn effect_region(layer: &Layer, rect: Rect, cx: &Ctx) -> (Rect, bool) {
    let m = effects::margin(layer);
    let region = effect_source_bounds(layer, cx.canvas).inflate(m).intersect(&cx.canvas.inflate(m));
    let clip = *cx.fx_clip.lock().unwrap_or_else(|e| e.into_inner());
    match clip {
        Some(c) if c.contains_rect(&rect) && (shapeless(layer) || cx.fx_over_budget) && effects::maps_are_local(layer) => {
            let part = region.intersect(&c.inflate(m.saturating_mul(2)));
            (part, part != region)
        }
        _ => (region, false),
    }
}

/// Whether the effect maps of the visible layers of `layers` (groups included), each over its
/// whole region, would take more than the effect cache budget together. A render needs all of
/// them, so when they don't fit, building one evicts the next one needed and every render builds
/// them all again, seconds even for a small rect (1.8-4.4 s per render on a 9000 × 6000 document
/// with three full drop-shadowed layers). Counted as [`effects::FxMaps::bytes`] counts them, with
/// only the shape and one map per enabled effect: a lower bound.
fn fx_over_budget(layers: &[Layer], canvas: Rect) -> bool {
    fx_region_bytes(layers, canvas) > effect_cache_budget() as u64
}

/// The lower bound [`fx_over_budget`] compares with the budget.
fn fx_region_bytes(layers: &[Layer], canvas: Rect) -> u64 {
    fn bytes(layers: &[Layer], canvas: Rect, depth: u32) -> u64 {
        let mut total = 0u64;
        for l in layers.iter().filter(|l| l.visible) {
            if effects::has_effects(l) {
                let m = effects::margin(l);
                let region = effect_source_bounds(l, canvas).inflate(m).intersect(&canvas.inflate(m));
                let maps = 1 + l.effects.items.iter().filter(|e| e.enabled()).count() as u64;
                let px = u64::from(region.width()) * u64::from(region.height());
                total = total.saturating_add(maps.saturating_mul(px).saturating_mul(4));
            }
            if let LayerContent::Group(g) = &l.content
                && depth < PREPARE_DEPTH
            {
                total = total.saturating_add(bytes(&g.children, canvas, depth + 1));
            }
        }
        total
    }
    bytes(layers, canvas, 0)
}

/// The layer's effect maps over its whole region (layer bounds grown by the effect reach, within
/// the canvas grown likewise), built once per layer state and shared by every tile.
fn effect_maps(layer: &Layer, cx: &Ctx) -> std::sync::Arc<effects::FxMaps> {
    let m = effects::margin(layer);
    let region = effect_source_bounds(layer, cx.canvas).inflate(m).intersect(&cx.canvas.inflate(m));
    effect_maps_over(layer, region, false, cx)
}

/// The layer's effect maps over its region (layer bounds grown by the effect reach, within the
/// canvas grown likewise; see [`effect_region`]), built once per layer state and shared by every
/// tile. `rect` is what the caller composites the layer over (see [`effect_region`]).
fn effect_maps_in(layer: &Layer, rect: Rect, cx: &Ctx) -> std::sync::Arc<effects::FxMaps> {
    let (region, clipped) = effect_region(layer, rect, cx);
    effect_maps_over(layer, region, clipped, cx)
}

/// [`effect_maps_in`] over `region`; `clipped`: the region is cut to the render rectangle.
fn effect_maps_over(layer: &Layer, region: Rect, clipped: bool, cx: &Ctx) -> std::sync::Arc<effects::FxMaps> {
    use std::hash::{Hash, Hasher};
    static NO_CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *NO_CACHE.get_or_init(|| std::env::var_os("PHOTOSPLICE_FX_NOCACHE").is_some()) {
        let shape = if region.is_empty() { Vec::new() } else { effect_shape(layer, region, cx) };
        return std::sync::Arc::new(effects::build_maps_prepared(layer, shape, region, &cx.light, &texture_ctx(layer, region, cx), cx.patterns));
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cx.layer_keys.identity(layer, cx.doc).hash(&mut h);
    (region.x0, region.y0, region.x1, region.y1).hash(&mut h);
    (cx.light.angle.to_bits(), cx.light.altitude.to_bits()).hash(&mut h);
    let key = h.finish();
    // Prepared for this render (see `prepare_effects`): no global lookup, no build.
    if let Some((m, _)) = cx.fx_maps.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return m.clone();
    }
    let maps = cached_effect_maps(layer, region, key, cx);
    cx.fx_maps.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert((maps, clipped)).0.clone()
}

/// The layer's effect maps from the global cache, built on a miss.
///
/// Never waits for another thread's build (#276): this can run on a Rayon worker inside a tile,
/// and the build itself runs Rayon work. A worker waiting on that work may steal another tile of
/// the same layer; had it blocked on a once-init held further up its own stack, it would deadlock.
/// Instead a miss builds the maps here and the first finished build is kept. Renders build every
/// layer's maps before their parallel tiles (`prepare_effects`), so tiles rarely miss.
fn cached_effect_maps(layer: &Layer, region: Rect, key: u64, cx: &Ctx) -> std::sync::Arc<effects::FxMaps> {
    let slot = {
        let mut c = fx_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = c.map.get(&key) {
            s.clone()
        } else {
            let s: FxSlot = Default::default();
            c.map.insert(key, s.clone());
            c.order.push_back(key);
            s
        }
    };
    let maps = match slot.get() {
        Some(e) => e.maps.clone(),
        None => {
            let shape: Vec<f32> = if region.is_empty() { Vec::new() } else { effect_shape(layer, region, cx) };
            let maps = effects::build_maps_prepared(layer, shape, region, &cx.light, &texture_ctx(layer, region, cx), cx.patterns);
            let mut pin = Vec::new();
            layer_identity(layer, &mut std::collections::hash_map::DefaultHasher::new(), &mut |t| pin.push(std::sync::Arc::downgrade(t)));
            // The maps, plus what each reserved tile address keeps allocated.
            let bytes =
                maps.bytes().saturating_add(pin.len().saturating_mul(std::mem::size_of::<photosplice_raster::Tile>() + 2 * std::mem::size_of::<usize>()));
            let maps = std::sync::Arc::new(maps);
            if slot.set(FxEntry { maps: maps.clone(), _pin: pin, bytes }).is_ok() {
                // Counted exactly once, by the build that filled the slot, and only while the
                // slot is still cached (eviction may have dropped it meanwhile).
                let mut c = fx_cache().lock().unwrap_or_else(|e| e.into_inner());
                if c.map.get(&key).is_some_and(|s| std::sync::Arc::ptr_eq(s, &slot)) {
                    c.bytes += bytes;
                }
            }
            // A concurrent build that finished first wins, so every tile shares one map.
            slot.get().map_or(maps, |e| e.maps.clone())
        }
    };
    // Evict the oldest entries over budget (never the one just used).
    let mut c = fx_cache().lock().unwrap_or_else(|e| e.into_inner());
    let budget = effect_cache_budget();
    while c.bytes > budget && c.order.len() > 1 {
        let Some(old) = c.order.pop_front() else { break };
        if old == key {
            c.order.push_back(old);
            continue;
        }
        if let Some(s) = c.map.remove(&old) {
            c.bytes = c.bytes.saturating_sub(s.get().map_or(0, |e| e.bytes));
        }
    }
    // The current entry alone over the budget: its callers hold the maps, the cache must not.
    if c.bytes > budget
        && let Some(s) = c.map.remove(&key)
    {
        c.order.retain(|k| *k != key);
        c.bytes = c.bytes.saturating_sub(s.get().map_or(0, |e| e.bytes));
    }
    maps
}

fn texture_ctx<'a>(layer: &Layer, region: Rect, cx: &Ctx<'a>) -> effects::TextureCtx<'a> {
    let sb = effect_frame(layer, cx.canvas);
    effects::TextureCtx { rect: region, patterns: cx.patterns.source(), anchor: layer.effects.reference.unwrap_or((f64::from(sb.x0), f64::from(sb.y0))) }
}

/// Composite `layer` onto `base` restricted to the base's alpha (clipping mask semantics),
/// honouring its channel restrictions and Blend If.
fn composite_atop(layer: &Layer, base: &mut Buffer, cx: &Ctx) {
    let w = channel_weights(layer, cx.mode);
    let blend_if = blend_if_active(layer, cx.mode);
    let before = (w.is_some() || blend_if).then(|| base.clone());
    composite_atop_any(layer, base, cx);
    if let Some(before) = &before {
        if let Some(w) = w {
            restore_channels(base, before, w);
        }
        if blend_if {
            apply_blend_if(layer, before, base, cx);
        }
    }
}

fn composite_atop_any(layer: &Layer, base: &mut Buffer, cx: &Ctx) {
    let rect = base.rect;
    if let LayerContent::Adjustment(adj) = &layer.content {
        let mut adjusted = base.clone();
        apply_adjustment(adj, &mut adjusted, cx);
        let mv = mask_vals(layer, rect, cx);
        let (opacity, fill) = adjustment_fill(layer);
        for (i, p) in base.px.iter_mut().enumerate() {
            let k = opacity * mask_k(&mv, i);
            let a = adjusted.px[i];
            if layer.blend == BlendMode::Dissolve {
                // Dissolve picks the adjusted pixel or the base, as for an unclipped adjustment.
                let x = rect.x0 + (i % rect.width() as usize) as i32;
                let y = rect.y0 + (i / rect.width() as usize) as i32;
                if k > 0.0 && dissolve_noise(x, y) < k {
                    *p = [a[0], a[1], a[2], p[3]];
                }
                continue;
            }
            let bl = blend::blend_rgb_fill(layer.blend, [p[0], p[1], p[2]], [a[0], a[1], a[2]], fill);
            for c in 0..3 {
                p[c] += (bl[c] - p[c]) * k;
            }
        }
        return;
    }
    if effects::has_effects(layer) {
        // Effects of a clipped layer are clipped to the base too: render
        // them over the base (treated as opaque) and keep the base's alpha.
        // The full-region effect maps already capture their neighbourhoods.
        // A mask that hides the effects applies to the finished result instead.
        let unmasked = effects_unmasked(layer);
        let hide = unmasked.as_ref().map(|_| effects_hiding_mask(layer, rect, cx));
        let layer = unmasked.as_ref().unwrap_or(layer);
        let (content, vstroke) = match split_parts(layer, rect, cx) {
            Some((fill, stroke, mask)) => (fill, Some((stroke, mask))),
            None => {
                let Some(content) = render_content(layer, rect, cx) else { return };
                (content, None)
            }
        };
        let vstroke = vstroke.as_ref().map(|(s, m)| effects::VectorStroke { stroke: s, mask: m.as_deref() });
        let mut opaque = Buffer { rect, px: base.px.iter().map(|p| [p[0], p[1], p[2], 1.0]).collect() };
        let maps = effect_maps_in(layer, rect, cx);
        effects::composite_with_effects_prepared(
            layer,
            &content,
            &mut opaque,
            &maps,
            effect_frame(layer, cx.canvas),
            cx.canvas,
            cx.patterns,
            vstroke,
        );
        if let Some(m) = &hide {
            for ((o, p), k) in opaque.px.iter_mut().zip(&base.px).zip(m) {
                *o = knockout::mix([p[0], p[1], p[2], 1.0], *o, *k);
            }
        }
        for (p, o) in base.px.iter_mut().zip(&opaque.px) {
            if p[3] > 0.0 {
                *p = [o[0], o[1], o[2], p[3]];
            }
        }
        return;
    }
    // A stroked shape's Fill fades its interior alone ([`split_layer_fill`]).
    let (content, opacity, split) = match split_layer_fill(layer).then(|| split_parts(layer, rect, cx)).flatten() {
        Some((mut content, stroke, mask)) => {
            merge_shape_stroke(&mut content, &stroke, &mask, layer.fill_opacity);
            (content, layer.opacity, true)
        }
        None => {
            let Some(content) = render_content(layer, rect, cx) else { return };
            (content, layer.opacity * layer.fill_opacity, false)
        }
    };
    let gamma = text_gamma(layer);
    // Clipped, the special eight take Fill inside the blend as unclipped ([`blend_layer_into`]):
    // Opacity covers the base, and with Transparency Shapes Layer off the layer's own alpha is
    // Fill too (Reference, a Linear Light layer at Fill 40% clipped to an opaque base). A split
    // shape has taken Fill already and blends its stroke in full, as unclipped.
    let fill = layer.fill_opacity.clamp(0.0, 1.0);
    let special = !split && psblend::fill_is_special(layer.blend) && (fill < 1.0 || !layer.transparency_shapes);
    let mv = (special && !layer.transparency_shapes).then(|| mask_vals(layer, rect, cx)).flatten();
    for (i, p) in base.px.iter_mut().enumerate() {
        let alpha = p[3];
        if alpha <= 0.0 {
            continue;
        }
        let s = content.px[i];
        if special {
            // `content` carries alpha × masks; without Transparency Shapes split them again.
            let (m, f) = if layer.transparency_shapes {
                (s[3], fill)
            } else {
                let m = mv.as_ref().map_or(1.0, |v| v.get(i).copied().unwrap_or(1.0));
                (m, if m > 0.0 { fill * (s[3] / m).clamp(0.0, 1.0) } else { 0.0 })
            };
            if m <= 0.0 || f <= 0.0 {
                // Zero Fill is the base, exactly.
                continue;
            }
            let r = psblend::composite_fill(layer.blend, [p[0], p[1], p[2], 1.0], [s[0], s[1], s[2], m], layer.opacity, f, gamma);
            *p = [r[0], r[1], r[2], alpha];
            continue;
        }
        if layer.blend == BlendMode::Dissolve {
            // Clipping preserves the base's alpha. Dissolve still picks source pixels by their
            // coverage instead of mixing the colours continuously.
            let x = rect.x0 + (i % rect.width() as usize) as i32;
            let y = rect.y0 + (i / rect.width() as usize) as i32;
            if dissolve_noise(x, y) < s[3] * opacity {
                *p = [s[0], s[1], s[2], alpha];
            }
            continue;
        }
        // Blend as if the base were opaque, then keep the base's alpha.
        let r = blend::composite_gamma(layer.blend, [p[0], p[1], p[2], 1.0], s, opacity, gamma);
        *p = [r[0], r[1], r[2], alpha];
    }
}

/// Blend an isolated layer buffer into the backdrop.
fn blend_into(backdrop: &mut Buffer, src: &Buffer, mode: BlendMode, opacity: f32) {
    blend_into_g(backdrop, src, mode, opacity, 1.0);
}

/// `layer`'s masked content `src` blended into the backdrop with its own mode, Opacity and Fill
/// ([`blend_into_fill`]). With Transparency Shapes Layer off, the special eight
/// ([`psblend::fill_is_special`]) take the layer's own transparency (its content's alpha, not its
/// masks) inside the blend, as Fill: Reference composites a pixel of alpha `a` at Fill `f` as an
/// opaque one at Fill `a × f`, covering the backdrop with Opacity × masks only (measured on
/// generated documents: 12 modes, Opacity 100/53, Fill 100/50, alpha 10-100 %, a 10-100 % mask,
/// within 2 levels). Other modes look the same either way.
fn blend_layer_into(backdrop: &mut Buffer, src: &Buffer, layer: &Layer, cx: &Ctx, gamma: f32) {
    let (mode, opacity, fill) = (layer.blend, layer.opacity, layer.fill_opacity);
    if layer.transparency_shapes || !psblend::fill_is_special(mode) {
        return blend_into_fill(backdrop, src, mode, opacity, fill, gamma);
    }
    let mv = mask_vals(layer, backdrop.rect, cx);
    let fill = fill.clamp(0.0, 1.0);
    for (i, (b, s)) in backdrop.px.iter_mut().zip(&src.px).enumerate() {
        // `src` carries alpha × masks; split them again.
        let m = mv.as_ref().map_or(1.0, |v| v.get(i).copied().unwrap_or(1.0));
        if s[3] <= 0.0 || m <= 0.0 {
            continue;
        }
        let alpha = (s[3] / m).clamp(0.0, 1.0);
        *b = psblend::composite_fill(mode, *b, [s[0], s[1], s[2], m], opacity, fill * alpha, gamma);
    }
}

/// [`blend_into_g`] for a layer's own `opacity` and `fill`: Fill is part of the blend for
/// Photoshop's special eight ([`psblend::composite_fill`]), plain coverage otherwise.
fn blend_into_fill(backdrop: &mut Buffer, src: &Buffer, mode: BlendMode, opacity: f32, fill: f32, gamma: f32) {
    if fill >= 1.0 || !psblend::fill_is_special(mode) {
        return blend_into_g(backdrop, src, mode, opacity * fill, gamma);
    }
    for (b, s) in backdrop.px.iter_mut().zip(&src.px) {
        if s[3] > 0.0 {
            *b = psblend::composite_fill(mode, *b, *s, opacity, fill, gamma);
        }
    }
}

/// [`blend_into`] mixing coverage in a `gamma` space (type layers).
fn blend_into_g(backdrop: &mut Buffer, src: &Buffer, mode: BlendMode, opacity: f32, gamma: f32) {
    // The blend space is constant in this loop. Some TLS implementations synchronise even a
    // boolean read, so select the common Normal kernel once instead of once per pixel.
    if mode == BlendMode::Normal && gamma == 1.0 && !psblend::LAB_MIX.with(|l| l.get()) {
        for (i, b) in backdrop.px.iter_mut().enumerate() {
            let s = src.px[i];
            if s[3] <= 0.0 {
                continue;
            }
            *b = psblend::composite_normal_rgb(*b, s, opacity);
        }
        return;
    }
    let rect = backdrop.rect;
    let w = rect.width() as i32;
    for (i, b) in backdrop.px.iter_mut().enumerate() {
        let mut s = src.px[i];
        if s[3] <= 0.0 {
            continue;
        }
        let mut mode = mode;
        if mode == BlendMode::Dissolve {
            let x = rect.x0 + (i as i32 % w);
            let y = rect.y0 + (i as i32 / w);
            s[3] = if dissolve_noise(x, y) < s[3] * opacity { 1.0 } else { 0.0 };
            mode = BlendMode::Normal;
            *b = blend::composite(mode, *b, s, 1.0);
            continue;
        }
        *b = blend::composite_gamma(mode, *b, s, opacity, gamma);
    }
}

#[cfg(test)]
mod advanced_tests;
#[cfg(test)]
mod blending_tests;
#[cfg(test)]
mod soft_shape_tests;
#[cfg(test)]
mod stroke_tests;
#[cfg(test)]
mod exposure_dark_toe_tests;
#[cfg(test)]
mod tests;

