//! Type on a path: arc-length sampling of a [`TextPath`] and glyph placement along it.

use photosplice_doc::text::{TextPath, TextShape};

use crate::layout::{GlyphOrient, TextLayout};

/// Flattening steps per cubic segment.
const STEPS: usize = 48;
/// Segments beyond this are ignored (hostile files).
const MAX_SEGMENTS: usize = 4096;

/// A path flattened to a polyline with cumulative arc lengths.
#[derive(Clone, Debug)]
pub struct PathSampler {
    pts: Vec<[f32; 2]>,
    /// Arc length at each point (`cum[0] == 0`).
    cum: Vec<f32>,
    closed: bool,
}

fn cubic([p0, c1, c2, p1]: &[[f32; 2]; 4], t: f32) -> [f32; 2] {
    let u = 1.0 - t;
    let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
    [a * p0[0] + b * c1[0] + c * c2[0] + d * p1[0], a * p0[1] + b * c1[1] + c * c2[1] + d * p1[1]]
}

impl PathSampler {
    /// `None` when the path has no finite length.
    pub fn new(path: &TextPath) -> Option<Self> {
        let mut pts: Vec<[f32; 2]> = Vec::new();
        for seg in path.segments.iter().take(MAX_SEGMENTS) {
            if !seg.iter().flatten().all(|v| v.is_finite()) {
                return None;
            }
            let first = if pts.is_empty() { 0 } else { 1 };
            pts.extend((first..=STEPS).map(|i| cubic(seg, i as f32 / STEPS as f32)));
        }
        let mut cum = Vec::with_capacity(pts.len());
        let mut total = 0.0f32;
        let mut prev: Option<[f32; 2]> = None;
        for p in &pts {
            if let Some(q) = prev {
                total += (p[0] - q[0]).hypot(p[1] - q[1]);
            }
            cum.push(total);
            prev = Some(*p);
        }
        (total.is_finite() && total > 1e-3).then_some(Self { pts, cum, closed: path.closed })
    }

    pub fn length(&self) -> f32 {
        self.cum.last().copied().unwrap_or(0.0)
    }

    /// The point and unit tangent at arc length `s`; `None` past the ends of an open path.
    pub fn at(&self, s: f32) -> Option<([f32; 2], [f32; 2])> {
        let len = self.length();
        let s = if self.closed { s.rem_euclid(len) } else { s };
        if !s.is_finite() || !(-1e-3..=len + 1e-3).contains(&s) {
            return None;
        }
        let i = self.cum.partition_point(|&c| c < s).clamp(1, self.pts.len().saturating_sub(1));
        let (a, b) = (*self.pts.get(i - 1)?, *self.pts.get(i)?);
        let (ca, cb) = (*self.cum.get(i - 1)?, *self.cum.get(i)?);
        let seg = cb - ca;
        let t = if seg > 0.0 { ((s - ca) / seg).clamp(0.0, 1.0) } else { 0.0 };
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let d = dx.hypot(dy);
        let tan = if d > 0.0 { [dx / d, dy / d] } else { [1.0, 0.0] };
        Some(([a[0] + dx * t, a[1] + dy * t], tan))
    }

    /// The arc length at Bézier parameter `t` (segment index plus the parameter within it, as
    /// Reference's path frames give a range); a closed path wraps. `None` outside the path.
    pub fn param_length(&self, t: f32) -> Option<f32> {
        let n = (self.pts.len().checked_sub(1)? / STEPS) as f32;
        let t = if self.closed && n > 0.0 { t.rem_euclid(n) } else { t };
        if !t.is_finite() || !(0.0..=n).contains(&t) {
            return None;
        }
        let k = t * STEPS as f32;
        let i = (k.floor() as usize).min(self.cum.len().saturating_sub(2));
        let (a, b) = (*self.cum.get(i)?, *self.cum.get(i + 1).or(self.cum.get(i))?);
        Some(a + (b - a) * (k - i as f32).clamp(0.0, 1.0))
    }

    /// The Bézier parameter at arc length `s` (the inverse of [`Self::param_length`]); `None`
    /// off an open path's ends.
    pub fn length_param(&self, s: f32) -> Option<f32> {
        let len = self.length();
        let s = if self.closed { s.rem_euclid(len) } else { s };
        if !s.is_finite() || !(0.0..=len).contains(&s) {
            return None;
        }
        let i = self.cum.partition_point(|&c| c < s).clamp(1, self.cum.len().saturating_sub(1));
        let (a, b) = (*self.cum.get(i - 1)?, *self.cum.get(i)?);
        let f = if b > a { ((s - a) / (b - a)).clamp(0.0, 1.0) } else { 0.0 };
        Some(((i - 1) as f32 + f) / STEPS as f32)
    }

    /// Whether the path closes on itself.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// How many cubic segments were sampled.
    pub fn segment_count(&self) -> usize {
        self.pts.len().saturating_sub(1) / STEPS
    }

    /// The flattened path's points.
    pub fn points(&self) -> &[[f32; 2]] {
        &self.pts
    }

    /// The arc length of the path point nearest to `(x, y)`, and its distance.
    pub fn project(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let mut best: Option<(f32, f32)> = None;
        for (i, w) in self.pts.windows(2).enumerate() {
            let [a, b] = [w[0], w[1]];
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let l2 = dx * dx + dy * dy;
            let t = if l2 > 0.0 { (((x - a[0]) * dx + (y - a[1]) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
            let dist = (a[0] + dx * t - x).hypot(a[1] + dy * t - y);
            if best.is_none_or(|b| dist < b.1) {
                best = Some((self.cum.get(i).copied().unwrap_or(0.0) + l2.sqrt() * t, dist));
            }
        }
        best
    }
}

/// A `TextShape::Path` as the [`TextPath`] type is laid out along: its segments, its start (px
/// along the path) as a fraction of the path's length, and Flip as Reference flips type: hanging
/// below the path, reading the same way ([`TextPath::below`]). `None` for other shapes and paths
/// without length.
pub fn shape_path(shape: &TextShape) -> Option<TextPath> {
    let TextShape::Path { path, start, flip, end } = shape else { return None };
    let segments = path.segments().iter().map(|s| s.map(|p| [p.x as f32, p.y as f32])).collect();
    let mut out = TextPath { segments, closed: path.closed, start: 0.0, below: *flip, end: None };
    let len = PathSampler::new(&out)?.length();
    out.start = if start.is_finite() { start / len } else { 0.0 };
    out.end = end.filter(|e| e.is_finite()).map(|e| e / len);
    Some(out)
}

/// The path a type layer is laid out along, in text space: its own `TextShape::Path`, or the one
/// a file set it on. `None` for other type and vertical type.
pub fn layer_path(t: &photosplice_doc::TextLayer) -> Option<TextPath> {
    if t.orientation == photosplice_doc::text::Orientation::Vertical {
        return None;
    }
    shape_path(&t.shape).or_else(|| t.path.clone())
}

/// The room (px) the text has along `path`, from its start to its end ([`TextPath::end`]: the
/// path's end, or one turn of a closed path, by default). `None` for a path without length.
pub fn room(path: &TextPath) -> Option<f32> {
    let len = PathSampler::new(path)?.length();
    let start = if path.start.is_finite() { path.start } else { 0.0 };
    let end = path.end.filter(|e| e.is_finite()).unwrap_or(if path.closed { start + 1.0 } else { 1.0 });
    Some(((end - start) * len).max(0.0))
}

/// Bends a laid-out single-direction layout onto `path`: each glyph's advance centre goes to arc
/// length `start + x` on the path, the glyph turned to the path's direction with its baseline on
/// the path (lines below the first stand off it by their baseline). Glyphs past the ends of an
/// open path are dropped; underline and strikethrough are not drawn. Type hanging below its path
/// ([`TextPath::below`]) stands off it by `top`, the first line's ascender height: the glyph tops
/// touch the path (Reference 28 kit 94, flipped Arial).
pub(crate) fn place_on_path(out: &mut TextLayout, advances: &[f32], path: &TextPath, top: f32) {
    let Some(sampler) = PathSampler::new(path) else { return };
    let start = if path.start.is_finite() { path.start * sampler.length() } else { 0.0 };
    let base = out.lines.first().map_or(0.0, |l| l.baseline);
    let hang = if path.below && top.is_finite() { top } else { 0.0 };
    let mut kept = Vec::with_capacity(out.glyphs.len());
    for (g, &adv) in out.glyphs.iter().zip(advances) {
        let half = adv * 0.5;
        let Some((p, [c, s])) = sampler.at(start + g.x + half) else { continue };
        let dy = g.y - base + hang;
        let mut g = *g;
        // Rotation [c −s; s c] applied to the glyph-local offset (−half, dy).
        g.x = p[0] - c * half - s * dy;
        g.y = p[1] - s * half + c * dy;
        g.orient = GlyphOrient::Path { cos: c, sin: s };
        kept.push(g);
    }
    out.glyphs = kept;
    out.decorations.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TextEngine;
    use photosplice_doc::TextLayer;
    use photosplice_doc::text::{CharStyle, TextRun};

    fn layer(text: &str, path: Option<TextPath>) -> TextLayer {
        let style = CharStyle { size_pt: 20.0, ..CharStyle::default() };
        TextLayer { text: text.into(), runs: vec![TextRun { len: text.len(), style }], path, ..Default::default() }
    }

    fn line(x0: f32, x1: f32) -> TextPath {
        TextPath { segments: vec![[[x0, 0.0], [x0 + (x1 - x0) / 3.0, 0.0], [x0 + 2.0 * (x1 - x0) / 3.0, 0.0], [x1, 0.0]]], ..Default::default() }
    }

    /// Path text is one line as wide as its room between start and end: a word past the end is
    /// not drawn (Reference shows "Hello" of "Hello path text" ending inside "path"), and centred
    /// text sits midway between start and end.
    #[test]
    fn path_text_wraps_at_its_end_and_aligns_between_start_and_end() {
        let mut e = TextEngine::new();
        let full = e.layout(&layer("Hello path text", Some(line(0.0, 400.0))), 72.0);
        assert_eq!(full.glyphs.len(), 15);
        let hello = full.glyphs.get(4).map(|g| g.x).unwrap();
        // Ending a little past "Hello": the rest wraps out of sight.
        let cut = TextPath { end: Some((hello + 20.0) / 400.0), ..line(0.0, 400.0) };
        assert_eq!(room(&cut).map(|r| r.round()), Some((hello + 20.0).round()));
        let l = e.layout(&layer("Hello path text", Some(cut)), 72.0);
        assert!((5..=6).contains(&l.glyphs.len()), "only Hello (and its space): {}", l.glyphs.len());
        // Centred between start (100 px) and end (300 px).
        let mut t = layer("Hi", Some(TextPath { start: 0.25, end: Some(0.75), ..line(0.0, 400.0) }));
        t.paragraphs = vec![photosplice_doc::text::ParagraphRun {
            len: 2,
            style: photosplice_doc::text::ParagraphStyle { align: photosplice_doc::text::TextAlign::Center, ..Default::default() },
        }];
        let l = e.layout(&t, 72.0);
        let (x0, x1) = (l.glyphs.first().unwrap().x, l.glyphs.last().unwrap().x);
        assert!(((x0 + x1) / 2.0 - 200.0).abs() < 15.0, "{x0}..{x1}");
        // No room: nothing past the start shows, no panic.
        assert!(room(&TextPath { start: 0.5, end: Some(0.25), ..line(0.0, 400.0) }) == Some(0.0));
    }

    /// Type below its path keeps its reading direction and stands off the path by the first
    /// line's ascender height: the glyph tops touch it.
    #[test]
    fn type_below_its_path_hangs_from_it() {
        let mut e = TextEngine::new();
        let on = e.layout(&layer("H", Some(line(0.0, 200.0))), 72.0);
        let below = e.layout(&layer("H", Some(TextPath { below: true, ..line(0.0, 200.0) })), 72.0);
        let (a, b) = (on.glyphs.first().unwrap(), below.glyphs.first().unwrap());
        assert!((a.x - b.x).abs() < 1e-3, "same place along the path");
        // 20 pt type: an ascender about 0.7 em high.
        assert!((12.0..17.0).contains(&(b.y - a.y)), "baseline {} → {}", a.y, b.y);
        assert!(matches!(b.orient, GlyphOrient::Path { cos, .. } if cos > 0.99), "reads the same way");
    }

    /// A Bézier parameter maps to arc length segment by segment; a closed path wraps, an open
    /// one has nothing past its ends.
    #[test]
    fn bezier_parameters_map_to_arc_length() {
        let mut p = line(0.0, 90.0);
        p.segments.push([[90.0, 0.0], [90.0, 10.0], [90.0, 20.0], [90.0, 30.0]]);
        let s = PathSampler::new(&p).unwrap();
        let near = |a: Option<f32>, b: f32| a.is_some_and(|a| (a - b).abs() < 1e-3);
        assert!(near(s.param_length(0.0), 0.0));
        assert!(near(s.param_length(0.5), 45.0));
        assert!(near(s.param_length(1.0), 90.0));
        assert!(near(s.param_length(1.5), 105.0));
        assert!(near(s.param_length(2.0), 120.0));
        for bad in [-0.1, 2.1, f32::NAN, f32::INFINITY] {
            assert_eq!(s.param_length(bad), None, "{bad}");
        }
        // And back: arc length to parameter.
        assert_eq!(s.segment_count(), 2);
        for (len, t) in [(0.0, 0.0), (45.0, 0.5), (105.0, 1.5), (120.0, 2.0)] {
            assert!(s.length_param(len).is_some_and(|v| (v - t).abs() < 1e-3), "{len}");
        }
        for bad in [-1.0, 121.0, f32::NAN] {
            assert_eq!(s.length_param(bad), None, "{bad}");
        }
        p.closed = true;
        let s = PathSampler::new(&p).unwrap();
        assert!(near(s.param_length(2.5), 45.0));
        assert!(near(s.param_length(-0.5), 105.0));
        assert_eq!(s.param_length(f32::NAN), None);
        assert!(s.length_param(165.0).is_some_and(|v| (v - 0.5).abs() < 1e-3), "a closed path wraps");
    }

    #[test]
    fn samples_a_straight_path_by_arc_length() {
        let s = PathSampler::new(&line(10.0, 110.0)).unwrap();
        assert!((s.length() - 100.0).abs() < 1e-3);
        let (p, t) = s.at(25.0).unwrap();
        assert!((p[0] - 35.0).abs() < 1e-3 && p[1].abs() < 1e-6 && (t[0] - 1.0).abs() < 1e-6);
        assert!(s.at(101.0).is_none(), "an open path ends");
        assert!((s.project(60.0, 7.0).unwrap().0 - 50.0).abs() < 1e-3);
    }

    #[test]
    fn closed_paths_wrap_and_bad_paths_are_rejected() {
        let mut p = line(0.0, 50.0);
        p.closed = true;
        let s = PathSampler::new(&p).unwrap();
        assert!((s.at(60.0).unwrap().0[0] - 10.0).abs() < 1e-3);
        assert!(PathSampler::new(&TextPath::default()).is_none());
        assert!(PathSampler::new(&TextPath { segments: vec![[[f32::NAN, 0.0]; 4]], ..Default::default() }).is_none());
        assert!(PathSampler::new(&TextPath { segments: vec![[[3.0, 3.0]; 4]], ..Default::default() }).is_none(), "zero length");
    }

    #[test]
    fn glyphs_follow_the_path() {
        let mut e = TextEngine::new();
        let flat = e.layout(&layer("Hamburg", None), 72.0);
        // A straight path from (10, 50): the point layout, moved.
        let mut p = line(10.0, 410.0);
        p.segments[0].iter_mut().for_each(|q| q[1] = 50.0);
        let on = e.layout(&layer("Hamburg", Some(p.clone())), 72.0);
        assert_eq!(on.glyphs.len(), flat.glyphs.len());
        for (a, b) in flat.glyphs.iter().zip(&on.glyphs) {
            assert!((b.x - a.x - 10.0).abs() < 0.05 && (b.y - a.y - 50.0).abs() < 0.05, "{a:?} → {b:?}");
            assert!(matches!(b.orient, GlyphOrient::Path { cos, sin } if (cos - 1.0).abs() < 1e-4 && sin.abs() < 1e-4));
        }
        // Running down the canvas, glyphs turn 90° clockwise; from the middle of the path on.
        let down = TextPath { segments: vec![[[0.0, 0.0], [0.0, 100.0], [0.0, 200.0], [0.0, 300.0]]], start: 0.5, ..Default::default() };
        let l = e.layout(&layer("H", Some(down)), 72.0);
        let g = l.glyphs.first().unwrap();
        assert!(matches!(g.orient, GlyphOrient::Path { cos, sin } if cos.abs() < 1e-4 && (sin - 1.0).abs() < 1e-4));
        assert!(g.x.abs() < 1e-3 && (g.y - 150.0).abs() < 1e-3, "{g:?}");
        // Past the end of an open path, glyphs are dropped.
        p.segments = vec![[[0.0, 0.0], [10.0, 0.0], [20.0, 0.0], [30.0, 0.0]]];
        assert!(e.layout(&layer("Hamburg", Some(p)), 72.0).glyphs.len() < flat.glyphs.len());
        // The glyphs render (rotated outlines included in the ink).
        let r = crate::render::ink_rect(&l, &photosplice_geom::Affine::IDENTITY);
        // Turned 90° clockwise, the glyph's top points right.
        assert!(r.width() > 0 && r.y0 >= 140 && r.x0 >= -2, "{r:?}");
    }

    #[test]
    fn degenerate_paths_leave_the_point_layout() {
        let mut e = TextEngine::new();
        let flat = e.layout(&layer("Hi", None), 72.0);
        for p in [TextPath::default(), TextPath { segments: vec![[[1.0, 1.0]; 4]], closed: true, start: f32::NAN, ..Default::default() }] {
            let l = e.layout(&layer("Hi", Some(p)), 72.0);
            assert_eq!(l.glyphs, flat.glyphs);
        }
        let l = e.layout(&layer("Hi", Some(TextPath { start: f32::INFINITY, ..line(0.0, 100.0) })), 72.0);
        assert_eq!(l.glyphs.len(), flat.glyphs.len(), "a bad start falls back to the path start");
    }
}
