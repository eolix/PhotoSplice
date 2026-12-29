//! SVG export (Export As › SVG), the way Reference's Export As writes one: each visible layer as
//! an element named after it (`id`, with `data-name` keeping the original name), paints in CSS
//! classes. Shape layers and solid colour fills become `<path>`/`<rect>` elements; their path
//! operations are kept exactly (in SVG masks when one path can't hold them), inside and outside
//! strokes are a doubled stroke masked to that side, and type in one colour becomes its glyph
//! outlines. What SVG can't hold (pixels, layer styles, masks, gradient and pattern paints,
//! clipping masks, blend modes CSS lacks) is drawn by the compositor into an embedded PNG
//! `<image>`, so the drawing still looks as it does here; an adjustment layer flattens itself
//! and everything below it into one image. Hidden layers are left out. Colours are sRGB.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use photosplice_color::{BlendMode, Color, ColorMode};
use photosplice_doc::vector::{FillRule, Path, PathOp, StrokeAlign, Subpath};
use photosplice_doc::{Document, Fill, Knot, Layer, LayerContent, ShapeStroke};
use photosplice_geom::Rect;

use crate::{ExportResult, IoError};

/// Largest canvas an embedded image is rendered at (its RGBA8 buffer is 4 bytes a pixel).
const MAX_IMAGE_PIXELS: u64 = 1 << 28;

/// `doc` as an SVG file.
pub fn export(doc: &Document) -> Result<ExportResult, IoError> {
    let mut w = Writer::new(doc)?;
    w.list(&doc.layers, 1)?;
    let mut out = String::new();
    let (cw, ch) = (doc.size.width, doc.size.height);
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"{cw}\" height=\"{ch}\" viewBox=\"0 0 {cw} {ch}\">"
    );
    if !w.classes.is_empty() || !w.defs.is_empty() {
        out.push_str("  <defs>\n");
        if !w.classes.is_empty() {
            out.push_str("    <style>\n");
            for (i, style) in w.classes.iter().enumerate() {
                let _ = writeln!(out, "      .cls-{} {{ {style} }}", i + 1);
            }
            out.push_str("    </style>\n");
        }
        out.push_str(&w.defs);
        out.push_str("  </defs>\n");
    }
    out.push_str(&w.body);
    out.push_str("</svg>\n");
    let mut warnings = Vec::new();
    if w.images > 0 {
        warnings.push(format!(
            "{} {} written as embedded images (pixels, layer styles, masks, gradients, patterns, clipping or blend modes SVG can't hold)",
            w.images,
            if w.images == 1 { "layer was" } else { "layers were" }
        ));
    }
    Ok(ExportResult { bytes: out.into_bytes(), warnings })
}

struct Writer<'a> {
    doc: &'a Document,
    /// The document's RGB profile to sRGB, when it has one that isn't sRGB.
    to_srgb: Option<Arc<photosplice_cms::Transform>>,
    /// Class styles; class `cls-{i + 1}` is `classes[i]`.
    classes: Vec<String>,
    class_of: HashMap<String, usize>,
    defs: String,
    body: String,
    ids: HashSet<String>,
    next_def: usize,
    /// Layers written as images.
    images: usize,
}

/// A fill area: one `<path>` (with its fill rule), or a luminance mask built in `<defs>`.
enum Area {
    Path { d: String, evenodd: bool },
    Mask(String),
}

impl<'a> Writer<'a> {
    fn new(doc: &'a Document) -> Result<Self, IoError> {
        let to_srgb = match (&doc.icc_profile, doc.mode) {
            (Some(bytes), ColorMode::Rgb) => {
                let src = photosplice_cms::Profile::parse(bytes).map_err(|e| IoError::Unsupported(format!("invalid colour profile: {e}")))?;
                let srgb = photosplice_cms::Builtin::Srgb.profile();
                if src.content_hash() == srgb.content_hash() || src.color_space != photosplice_cms::ColorSpace::Rgb {
                    None
                } else {
                    Some(photosplice_cms::transform::cached(&src, srgb, Default::default()).map_err(|e| IoError::Unsupported(e.to_string()))?)
                }
            }
            _ => None,
        };
        Ok(Writer {
            doc,
            to_srgb,
            classes: Vec::new(),
            class_of: HashMap::new(),
            defs: String::new(),
            body: String::new(),
            ids: HashSet::new(),
            next_def: 0,
            images: 0,
        })
    }

    /// Writes a bottom-to-top layer list at `depth` (indentation).
    fn list(&mut self, layers: &[Layer], depth: usize) -> Result<(), IoError> {
        if depth > photosplice_doc::MAX_GROUP_DEPTH + 2 {
            return Err(IoError::Unsupported("layers nested too deep for SVG export".into()));
        }
        // Everything up to the top-most layer that draws with the pixels below it (an adjustment,
        // a blend mode CSS lacks, a knockout) is one image; then the layers above it.
        let mut start = 0;
        if let Some(mut p) = layers.iter().rposition(|l| self.reads_below(l)) {
            while layers.get(p + 1).is_some_and(|l| l.clipped) {
                p += 1;
            }
            let unit: Vec<Layer> = layers.get(..=p).unwrap_or_default().to_vec();
            let name = unit.iter().rev().find(|l| l.visible).map_or_else(|| "Layer".to_string(), |l| l.name.clone());
            self.image(unit, &name, None, depth)?;
            start = p + 1;
        }
        let rest = layers.get(start..).unwrap_or_default();
        let mut i = 0;
        while let Some(l) = rest.get(i) {
            // A clipping mask's base and the layers clipped to it are drawn together.
            let run = 1 + rest.get(i + 1..).unwrap_or_default().iter().take_while(|c| c.clipped).count();
            if run > 1 && l.visible {
                let unit: Vec<Layer> = rest.get(i..i + run).unwrap_or_default().to_vec();
                self.image(unit, &l.name, None, depth)?;
            } else if !l.clipped || run == 1 {
                self.layer(l, depth)?;
            }
            i += run;
        }
        Ok(())
    }

    /// Whether `l` draws with the pixels below it in a way SVG can't express.
    fn reads_below(&self, l: &Layer) -> bool {
        if !l.visible {
            return false;
        }
        match &l.content {
            LayerContent::Adjustment(_) => true,
            LayerContent::Group(g) if l.blend == BlendMode::PassThrough => g.children.iter().any(|c| self.reads_below(c)),
            _ => l.knockout != photosplice_doc::Knockout::None || (l.blend != BlendMode::PassThrough && css_blend(l.blend, self.doc.mode).is_none()),
        }
    }

    fn layer(&mut self, l: &Layer, depth: usize) -> Result<(), IoError> {
        if !l.visible {
            return Ok(());
        }
        let style = layer_style(l, self.doc.mode, !matches!(l.content, LayerContent::Group(_)));
        let plain = !has_effects(l) && l.mask.as_ref().is_none_or(|m| !m.enabled) && l.blend_if.is_default() && !l.clipped;
        match &l.content {
            LayerContent::Group(g) if plain && l.vector_mask.as_ref().is_none_or(|m| !m.enabled) && g.artboard.is_none() && g.frame_stroke.is_none() => {
                let isolate = l.blend == BlendMode::Normal && g.children.iter().any(|c| c.visible && css_blend(c.blend, self.doc.mode).is_some());
                let mut style = style;
                if isolate {
                    style.push("isolation: isolate".into());
                }
                let attrs = self.name_attrs(&l.name);
                let _ = writeln!(self.body, "{}<g{attrs}{}>", indent(depth), style_attr(&style));
                self.list(&g.children, depth + 1)?;
                let _ = writeln!(self.body, "{}</g>", indent(depth));
                return Ok(());
            }
            LayerContent::Shape(sh) if plain && l.vector_mask.as_ref().is_none_or(|m| !m.enabled) && sh.density >= 1.0 && sh.feather <= 0.0 => {
                let path = photosplice_vector::fill_path(sh);
                let fill = match &sh.fill {
                    None => Some(None),
                    Some(Fill::Solid(c)) => Some(Some(*c)),
                    Some(_) => None,
                };
                let stroke = sh.stroke.as_ref().filter(|s| s.width > 0.0 && s.opacity > 0.0);
                if let Some(fill) = fill
                    && stroke.is_none_or(|s| matches!(s.paint, Fill::Solid(_)))
                    && self.shape(&l.name, &path, fill, stroke, &style, depth)
                {
                    return Ok(());
                }
            }
            LayerContent::Fill(Fill::Solid(c)) if plain => {
                let (w, h) = (self.doc.size.width, self.doc.size.height);
                match l.vector_mask.as_ref().filter(|m| m.enabled) {
                    None => {
                        let class = self.fill_class(*c);
                        let attrs = self.name_attrs(&l.name);
                        let _ = writeln!(self.body, "{}<rect{attrs} class=\"{class}\" width=\"{w}\" height=\"{h}\"{}/>", indent(depth), style_attr(&style));
                        return Ok(());
                    }
                    Some(m) if m.density >= 1.0 && m.feather <= 0.0 => {
                        if self.shape(&l.name, &m.path, Some(*c), None, &style, depth) {
                            return Ok(());
                        }
                    }
                    Some(_) => {}
                }
            }
            LayerContent::Text(t) if plain && l.vector_mask.as_ref().is_none_or(|m| !m.enabled) => {
                if let Some(d) = text_outlines(self.doc, t) {
                    let color = t.char_runs().first().map_or(t.color, |r| r.style.color);
                    let class = self.fill_class(color);
                    let attrs = self.name_attrs(&l.name);
                    let _ = writeln!(self.body, "{}<path{attrs} class=\"{class}\"{} d=\"{d}\"/>", indent(depth), style_attr(&style));
                    return Ok(());
                }
            }
            _ => {}
        }
        // The layer alone, drawn with Normal at full opacity; the element carries those.
        let mut alone = l.clone();
        alone.blend = BlendMode::Normal;
        alone.opacity = 1.0;
        alone.clipped = false;
        self.image(vec![alone], &l.name, Some(style), depth)
    }

    /// A shape: its fill and stroke. False when the path can't be written (it is inverted).
    fn shape(&mut self, name: &str, path: &Path, fill: Option<Color>, stroke: Option<&ShapeStroke>, style: &[String], depth: usize) -> bool {
        if path.inverted {
            return false;
        }
        if path.subpaths.iter().all(|s| s.knots.is_empty()) {
            return true;
        }
        let Some(area) = self.area(path) else { return false };
        let (w, h) = (self.doc.size.width, self.doc.size.height);
        let mut parts = Vec::new();
        if let Some(c) = fill {
            let class = self.fill_class(c);
            parts.push(match &area {
                Area::Path { d, evenodd } => format!("<path class=\"{class}\"{} d=\"{d}\"/>", rule_attr(*evenodd, "fill-rule")),
                Area::Mask(id) => format!("<rect class=\"{class}\" width=\"{w}\" height=\"{h}\" mask=\"url(#{id})\"/>"),
            });
        }
        if let Some(s) = stroke {
            let Fill::Solid(c) = &s.paint else { return false };
            let closed = path.subpaths.iter().all(|sp| sp.closed);
            let align = if closed { s.align } else { StrokeAlign::Center };
            let width = f64::from(s.width) * if align == StrokeAlign::Center { 1.0 } else { 2.0 };
            let class = self.stroke_class(*c, s, width);
            let mask = match align {
                StrokeAlign::Center => String::new(),
                StrokeAlign::Inside => format!(" mask=\"url(#{})\"", self.area_mask(&area, true)),
                StrokeAlign::Outside => format!(" mask=\"url(#{})\"", self.area_mask(&area, false)),
            };
            parts.push(format!("<path class=\"{class}\"{mask} d=\"{}\"/>", path_d(&path.subpaths)));
        }
        let attrs = self.name_attrs(name);
        let pad = indent(depth);
        match parts.as_slice() {
            [] => {}
            [one] => {
                // The element takes the layer's name and style.
                let el = one.replacen(" class=", &format!("{attrs}{} class=", style_attr(style)), 1);
                let _ = writeln!(self.body, "{pad}{el}");
            }
            _ => {
                let _ = writeln!(self.body, "{pad}<g{attrs}{}>", style_attr(style));
                for p in &parts {
                    let _ = writeln!(self.body, "{pad}  {p}");
                }
                let _ = writeln!(self.body, "{pad}</g>");
            }
        }
        true
    }

    /// The fill area of `path`: one SVG path when its components only combine (each component
    /// turned the same way, so non-zero filling unites them), else a luminance mask folding the
    /// components with their operations in order, as the compositor does.
    fn area(&mut self, path: &Path) -> Option<Area> {
        let comps = path.components();
        let evenodd = path.fill_rule == FillRule::EvenOdd;
        let combine = comps.iter().skip(1).all(|c| path.effective_op(c.start) == PathOp::Combine);
        if combine && (comps.len() == 1 || !evenodd) {
            let mut subs: Vec<Subpath> = Vec::with_capacity(path.subpaths.len());
            for c in &comps {
                let part = path.subpaths.get(c.clone())?;
                let turned = part.iter().map(signed_area).sum::<f64>() < 0.0 && comps.len() > 1;
                subs.extend(part.iter().map(|s| if turned { reversed(s) } else { s.clone() }));
            }
            return Some(Area::Path { d: path_d(&subs), evenodd });
        }
        let (w, h) = (self.doc.size.width, self.doc.size.height);
        let rule = rule_attr(evenodd, "fill-rule");
        let mut prev: Option<String> = None;
        for c in &comps {
            let d = path_d(path.subpaths.get(c.clone())?);
            let id = self.def_id("m");
            let shape = |fill: &str, mask: Option<&str>| {
                let mask = mask.map(|m| format!(" mask=\"url(#{m})\"")).unwrap_or_default();
                format!("<path fill=\"{fill}\"{rule}{mask} d=\"{d}\"/>")
            };
            let below = prev.as_deref().map(|p| format!("<rect width=\"{w}\" height=\"{h}\" fill=\"#fff\" mask=\"url(#{p})\"/>"));
            let content = match (prev.as_deref(), path.effective_op(c.start)) {
                (None, _) => shape("#fff", None),
                (Some(_), PathOp::Subtract) => format!("{}{}", below.unwrap_or_default(), shape("#000", None)),
                (Some(p), PathOp::Intersect) => shape("#fff", Some(p)),
                (Some(p), PathOp::Exclude) => format!("{}{}{}", below.unwrap_or_default(), shape("#fff", None), shape("#000", Some(p))),
                (Some(_), _) => format!("{}{}", below.unwrap_or_default(), shape("#fff", None)),
            };
            let _ = writeln!(self.defs, "    <mask id=\"{id}\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\">{content}</mask>");
            prev = Some(id);
        }
        prev.map(Area::Mask)
    }

    /// A mask showing the area (`inside`) or everything but it.
    fn area_mask(&mut self, area: &Area, inside: bool) -> String {
        let (w, h) = (self.doc.size.width, self.doc.size.height);
        let (paint, base) = if inside { ("#fff", String::new()) } else { ("#000", format!("<rect width=\"{w}\" height=\"{h}\" fill=\"#fff\"/>")) };
        let shape = match area {
            Area::Path { d, evenodd } => format!("<path fill=\"{paint}\"{} d=\"{d}\"/>", rule_attr(*evenodd, "fill-rule")),
            Area::Mask(m) => format!("<rect width=\"{w}\" height=\"{h}\" fill=\"{paint}\" mask=\"url(#{m})\"/>"),
        };
        let id = self.def_id("m");
        let _ = writeln!(self.defs, "    <mask id=\"{id}\" maskUnits=\"userSpaceOnUse\" x=\"0\" y=\"0\" width=\"{w}\" height=\"{h}\">{base}{shape}</mask>");
        id
    }

    /// `layers` drawn by the compositor into an embedded PNG, trimmed to what they cover.
    fn image(&mut self, layers: Vec<Layer>, name: &str, style: Option<Vec<String>>, depth: usize) -> Result<(), IoError> {
        if !layers.iter().any(|l| l.visible) {
            return Ok(());
        }
        let mut sub = self.doc.clone();
        sub.layers = layers;
        let Some((rect, png)) = self.render_png(&sub)? else { return Ok(()) };
        self.images += 1;
        let attrs = self.name_attrs(name);
        let style = style.map(|s| style_attr(&s)).unwrap_or_default();
        let _ = writeln!(
            self.body,
            "{}<image{attrs}{style} x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" xlink:href=\"data:image/png;base64,{}\"/>",
            indent(depth),
            rect.x0,
            rect.y0,
            rect.width(),
            rect.height(),
            base64(&png)
        );
        Ok(())
    }

    /// The composite of `sub` as sRGB RGBA8 PNG, trimmed to its non-transparent pixels; `None`
    /// when nothing shows.
    fn render_png(&self, sub: &Document) -> Result<Option<(Rect, Vec<u8>)>, IoError> {
        let canvas = sub.bounds();
        let (w, h) = (canvas.width() as usize, canvas.height() as usize);
        if (w as u64) * (h as u64) > MAX_IMAGE_PIXELS {
            return Err(IoError::Unsupported("the canvas is too large to embed its layers as SVG images".into()));
        }
        let mut px: Vec<u8> = Vec::new();
        px.try_reserve_exact(w * h * 4).map_err(|_| IoError::Unsupported("not enough memory to embed an SVG image".into()))?;
        px.resize(w * h * 4, 0);
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
        let _ = photosplice_compose::render_bands(sub, canvas, 0, |mut band| -> Result<(), ()> {
            if let Some(t) = &self.to_srgb {
                let flat: &mut [f32] = band.px.as_flattened_mut();
                t.apply(flat, 4);
            }
            let bw = band.rect.width() as usize;
            let top = (band.rect.y0 - canvas.y0).max(0) as usize;
            for (i, p) in band.px.iter().enumerate() {
                let (x, y) = (i % bw.max(1), top + i / bw.max(1));
                let q = |v: f32| if v.is_nan() { 0 } else { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
                let a = q(p[3]);
                if let Some(dst) = px.get_mut((y * w + x) * 4..(y * w + x) * 4 + 4) {
                    dst.copy_from_slice(&[q(p[0]), q(p[1]), q(p[2]), a]);
                }
                if a > 0 {
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                }
            }
            Ok(())
        });
        if x0 >= x1 || y0 >= y1 {
            return Ok(None);
        }
        let (cw, ch) = (x1 - x0, y1 - y0);
        let mut crop = Vec::with_capacity(cw * ch * 4);
        for y in y0..y1 {
            crop.extend_from_slice(px.get((y * w + x0) * 4..(y * w + x1) * 4).unwrap_or_default());
        }
        let img = photosplice_codecs::Image::from_u8(cw as u32, ch as u32, photosplice_codecs::ChannelLayout::Rgba, crop)
            .map_err(|e| IoError::Unsupported(e.to_string()))?;
        let png = photosplice_codecs::encode(&img, photosplice_codecs::Format::Png, &Default::default()).map_err(|e| IoError::Unsupported(e.to_string()))?;
        let rect = Rect::new(canvas.x0 + x0 as i32, canvas.y0 + y0 as i32, canvas.x0 + x1 as i32, canvas.y0 + y1 as i32);
        Ok(Some((rect, png)))
    }

    fn srgb(&self, c: Color) -> [f32; 3] {
        let mut rgb = c.to_rgb();
        if let Some(t) = &self.to_srgb
            && c.mode == ColorMode::Rgb
        {
            let mut p = [rgb[0], rgb[1], rgb[2], 1.0];
            t.apply(&mut p, 4);
            rgb = [p[0], p[1], p[2]];
        }
        rgb
    }

    fn fill_class(&mut self, c: Color) -> String {
        let mut style = format!("fill: {};", hex(self.srgb(c)));
        if c.alpha < 1.0 {
            let _ = write!(style, " fill-opacity: {};", num(f64::from(c.alpha.max(0.0))));
        }
        self.class(style)
    }

    fn stroke_class(&mut self, c: Color, s: &ShapeStroke, width: f64) -> String {
        let mut style = format!("fill: none; stroke: {}; stroke-width: {}px;", hex(self.srgb(c)), num(width));
        let opacity = f64::from(c.alpha.clamp(0.0, 1.0) * s.opacity.clamp(0.0, 1.0));
        if opacity < 1.0 {
            let _ = write!(style, " stroke-opacity: {};", num(opacity));
        }
        match s.cap {
            photosplice_doc::vector::LineCap::Butt => {}
            photosplice_doc::vector::LineCap::Round => style.push_str(" stroke-linecap: round;"),
            photosplice_doc::vector::LineCap::Square => style.push_str(" stroke-linecap: square;"),
        }
        match s.join {
            photosplice_doc::vector::LineJoin::Miter => {
                if (s.miter_limit - 4.0).abs() > 1e-3 && s.miter_limit.is_finite() {
                    let _ = write!(style, " stroke-miterlimit: {};", num(f64::from(s.miter_limit.max(1.0))));
                }
            }
            photosplice_doc::vector::LineJoin::Round => style.push_str(" stroke-linejoin: round;"),
            photosplice_doc::vector::LineJoin::Bevel => style.push_str(" stroke-linejoin: bevel;"),
        }
        // Dashes are multiples of the stroke's own width.
        let unit = f64::from(s.width);
        if !s.dashes.is_empty() && s.dashes.iter().any(|d| *d > 0.0) {
            let dashes: Vec<String> = s.dashes.iter().map(|d| num(f64::from(d.max(0.0)) * unit)).collect();
            let _ = write!(style, " stroke-dasharray: {};", dashes.join(" "));
            if s.dash_offset != 0.0 && s.dash_offset.is_finite() {
                let _ = write!(style, " stroke-dashoffset: {};", num(f64::from(s.dash_offset) * unit));
            }
        }
        self.class(style)
    }

    fn class(&mut self, style: String) -> String {
        let n = match self.class_of.get(&style) {
            Some(n) => *n,
            None => {
                self.classes.push(style.clone());
                let n = self.classes.len();
                self.class_of.insert(style, n);
                n
            }
        };
        format!("cls-{n}")
    }

    fn def_id(&mut self, prefix: &str) -> String {
        self.next_def += 1;
        format!("{prefix}{}", self.next_def)
    }

    /// ` id="…"` from a layer name (unique, a valid XML name), with ` data-name="…"` keeping the
    /// name when the id had to change it.
    fn name_attrs(&mut self, name: &str) -> String {
        let mut id: String = name.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        if id.is_empty() || id.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
            id.insert(0, '_');
        }
        let base = id.clone();
        let mut n = 1;
        while self.ids.contains(&id) {
            n += 1;
            id = format!("{base}-{n}");
        }
        self.ids.insert(id.clone());
        if id == name { format!(" id=\"{id}\"") } else { format!(" id=\"{id}\" data-name=\"{}\"", escape(name)) }
    }
}

fn has_effects(l: &Layer) -> bool {
    l.effects.enabled && l.effects.items.iter().any(photosplice_doc::effects::Effect::enabled)
}

/// The CSS `mix-blend-mode` of `b`; `None` when CSS has none (or the document blends in a model
/// CSS doesn't: CMYK, Lab).
fn css_blend(b: BlendMode, mode: ColorMode) -> Option<&'static str> {
    if matches!(b, BlendMode::Normal | BlendMode::PassThrough) {
        return Some("normal");
    }
    if !matches!(mode, ColorMode::Rgb | ColorMode::Grayscale | ColorMode::Indexed) {
        return None;
    }
    Some(match b {
        BlendMode::Darken => "darken",
        BlendMode::Multiply => "multiply",
        BlendMode::ColorBurn => "color-burn",
        BlendMode::Lighten => "lighten",
        BlendMode::Screen => "screen",
        BlendMode::ColorDodge => "color-dodge",
        BlendMode::Overlay => "overlay",
        BlendMode::SoftLight => "soft-light",
        BlendMode::HardLight => "hard-light",
        BlendMode::Difference => "difference",
        BlendMode::Exclusion => "exclusion",
        BlendMode::Hue => "hue",
        BlendMode::Saturation => "saturation",
        BlendMode::Color => "color",
        BlendMode::Luminosity => "luminosity",
        _ => return None,
    })
}

/// The layer's opacity (with its fill opacity, for layers without styles) and blend mode as CSS.
fn layer_style(l: &Layer, mode: ColorMode, with_fill: bool) -> Vec<String> {
    let mut out = Vec::new();
    let o = l.opacity.clamp(0.0, 1.0) * if with_fill { l.fill_opacity.clamp(0.0, 1.0) } else { 1.0 };
    if o < 1.0 {
        out.push(format!("opacity: {}", num(f64::from(o))));
    }
    if let Some(b) = css_blend(l.blend, mode).filter(|b| *b != "normal") {
        out.push(format!("mix-blend-mode: {b}"));
    }
    out
}

fn style_attr(style: &[String]) -> String {
    if style.is_empty() { String::new() } else { format!(" style=\"{}\"", style.join("; ")) }
}

fn rule_attr(evenodd: bool, name: &str) -> String {
    if evenodd { format!(" {name}=\"evenodd\"") } else { String::new() }
}

/// The glyph outlines of a type layer in one colour as path data; `None` for type SVG outlines
/// can't draw alone (several colours, underline, strikethrough, faux styles, nothing laid out).
fn text_outlines(doc: &Document, t: &photosplice_doc::TextLayer) -> Option<String> {
    let runs = t.char_runs();
    let first = runs.first().map_or(t.color, |r| r.style.color);
    if runs.iter().any(|r| r.style.color != first || r.style.underline || r.style.strikethrough || r.style.faux_bold || r.style.faux_italic) {
        return None;
    }
    let layout = photosplice_text::shared().lock().unwrap_or_else(|e| e.into_inner()).layout(t, doc.resolution_dpi);
    let warp = photosplice_text::render::layout_warp(&layout, t);
    let glyphs = photosplice_text::render::outlines(&layout, &t.transform, warp.as_ref());
    let mut d = String::new();
    use photosplice_text::render::PathEl;
    for el in glyphs.iter().flatten() {
        match el {
            PathEl::MoveTo(p) => push_cmd(&mut d, "M", &[*p]),
            PathEl::LineTo(p) => push_cmd(&mut d, "L", &[*p]),
            PathEl::QuadTo(c, p) => push_cmd(&mut d, "Q", &[*c, *p]),
            PathEl::CurveTo(a, b, p) => push_cmd(&mut d, "C", &[*a, *b, *p]),
            PathEl::Close => d.push('Z'),
        }
    }
    if d.is_empty() && !t.text.trim().is_empty() {
        return None;
    }
    Some(d)
}

fn push_cmd(d: &mut String, cmd: &str, pts: &[[f64; 2]]) {
    d.push_str(cmd);
    for (i, p) in pts.iter().enumerate() {
        if i > 0 {
            d.push(' ');
        }
        let _ = write!(d, "{} {}", num(p[0]), num(p[1]));
    }
}

/// SVG path data for `subpaths` (cubic segments, straight where both handles sit on their anchors).
fn path_d(subpaths: &[Subpath]) -> String {
    let mut d = String::new();
    for s in subpaths {
        let Some(first) = s.knots.first() else { continue };
        push_cmd(&mut d, "M", &[[first.anchor.x, first.anchor.y]]);
        let n = s.knots.len();
        let segments = if s.closed { n } else { n.saturating_sub(1) };
        for i in 0..segments {
            let (Some(a), Some(b)) = (s.knots.get(i), s.knots.get((i + 1) % n)) else { continue };
            segment(&mut d, a, b);
        }
        if s.closed {
            d.push('Z');
        }
    }
    d
}

fn segment(d: &mut String, a: &Knot, b: &Knot) {
    let same = |p: photosplice_geom::Point, q: photosplice_geom::Point| (p.x - q.x).abs() < 1e-9 && (p.y - q.y).abs() < 1e-9;
    if same(a.out_ctrl, a.anchor) && same(b.in_ctrl, b.anchor) {
        push_cmd(d, "L", &[[b.anchor.x, b.anchor.y]]);
    } else {
        push_cmd(d, "C", &[[a.out_ctrl.x, a.out_ctrl.y], [b.in_ctrl.x, b.in_ctrl.y], [b.anchor.x, b.anchor.y]]);
    }
}

/// Twice the signed area of the subpath's control polygon (its sign is the turning direction).
fn signed_area(s: &Subpath) -> f64 {
    let mut pts = Vec::with_capacity(s.knots.len() * 3);
    for k in &s.knots {
        pts.extend([k.in_ctrl, k.anchor, k.out_ctrl]);
    }
    let n = pts.len();
    (0..n).map(|i| pts.get(i).zip(pts.get((i + 1) % n)).map_or(0.0, |(p, q)| p.x * q.y - q.x * p.y)).sum()
}

/// The subpath run the other way.
fn reversed(s: &Subpath) -> Subpath {
    let knots = s.knots.iter().rev().map(|k| Knot { anchor: k.anchor, in_ctrl: k.out_ctrl, out_ctrl: k.in_ctrl, smooth: k.smooth }).collect();
    Subpath { closed: s.closed, knots, op: s.op }
}

fn hex(rgb: [f32; 3]) -> String {
    let q = |v: f32| if v.is_nan() { 0 } else { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    format!("#{:02x}{:02x}{:02x}", q(rgb[0]), q(rgb[1]), q(rgb[2]))
}

/// A number with at most three decimals, trailing zeros dropped.
fn num(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth.min(64))
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c if (c as u32) < 0x20 && c != '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk.first().copied().unwrap_or(0), chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let ch = |i: u32| char::from(T.get(((n >> i) & 63) as usize).copied().unwrap_or(b'A'));
        out.push(ch(18));
        out.push(ch(12));
        out.push(if chunk.len() > 1 { ch(6) } else { '=' });
        out.push(if chunk.len() > 2 { ch(0) } else { '=' });
    }
    out
}

#[cfg(test)]
#[path = "svg_export/tests.rs"]
mod tests;
