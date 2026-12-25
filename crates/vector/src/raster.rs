//! Anti-aliased polygon rasterizer with exact area coverage and boolean combination.
//!
//! Each pixel row is cut into horizontal sub-bands at every edge endpoint and every edge
//! crossing inside the row, so that within a sub-band all active edges span its full height and
//! keep their left-to-right order. Walking the edges in that order with one winding counter per
//! *component* tells, between any two consecutive edges, whether the region is inside the
//! combined shape (non-zero or even-odd per component, folded with the path operations). The
//! boundary edges of the inside intervals are then accumulated as signed trapezoid areas ("area
//! to the right of the edge", +1 for a left boundary, −1 for a right boundary) into a per-row
//! cell buffer whose prefix sum is the exact covered area of every pixel. This is the classic
//! scanline/area-coverage technique (see e.g. FreeType's gray rasterizer or libart), written
//! from first principles here; it needs no sub-sampling and handles overlapping components
//! exactly.

use photosplice_doc::{FillRule, PathOp};
use photosplice_geom::Rect;

/// Coverage below this is f32 round-off in the cell prefix sum, not area: it is well under half
/// a 16-bit step (7.6e-6), so 8- and 16-bit output is unchanged by dropping it.
const RESIDUE: f32 = 1e-6;

/// Work bounds for hostile geometry (thousands of edges ending inside one pixel row). Sub-bands
/// per row times the edges active in it is capped at `MAX_ROW_BAND_WORK`: past it, neighbouring
/// cuts are coalesced (never below `MAX_ROW_CUTS`), so real paths, dense type included, keep
/// their exact coverage. `MAX_ROW_EDGE_WORK` caps the edges evaluated per row before crossing
/// splits stop.
const MAX_ROW_CUTS: usize = 256;
const MAX_ROW_BAND_WORK: usize = 1 << 22;
const MAX_ROW_EDGE_WORK: usize = 1 << 21;

#[derive(Clone, Copy, Debug)]
struct Edge {
    x0: f64,
    y0: f64,
    y1: f64,
    /// +1 when the source segment runs downwards (y increasing), −1 upwards.
    dir: i32,
    comp: u32,
    dxdy: f64,
}

impl Edge {
    #[inline]
    fn x_at(&self, y: f64) -> f64 {
        self.x0 + (y - self.y0) * self.dxdy
    }
}

/// Polygon coordinates are clamped to `±COORD_LIMIT`: far outside any `i32` pixel rectangle,
/// and small enough that edge slopes and positions never overflow to infinity or NaN.
const COORD_LIMIT: f64 = 1e15;

/// A combination step: a component (set of polygons filled with `rule`) and how it folds into
/// the result so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component {
    pub op: PathOp,
    pub rule: FillRule,
}

/// A compiled set of polygons, ready to render coverage for any rectangle.
#[derive(Clone, Debug, Default)]
pub struct Rasterizer {
    /// Sorted by `y0`.
    edges: Vec<Edge>,
    comps: Vec<Component>,
    inverted: bool,
    bounds: Option<(f64, f64, f64, f64)>,
    /// Every component combines and none is inverted: inside = any component inside.
    union_only: bool,
    /// Coverage by point sampling ([`SAMPLES_X`] × [`SAMPLES_Y`] per pixel), as Reference
    /// renders vector masks and shapes, instead of exact area.
    sampled: bool,
}

/// Columns of Reference's anti-aliasing grid: a pixel is sampled at `(i + ½) / 17` across and
/// `(j + ½) / 15` down, 255 samples, so its coverage is a whole 8-bit level (Reference 2027,
/// axis-aligned shape fills, strokes and vector masks with edges at 0.1 … 0.9 of a pixel: every
/// vertical edge's coverage a multiple of 1/17, every horizontal one of 1/15, the counts those
/// sample centres give; the ±0.01 "noise" an exactly computed angled edge showed is this grid).
pub const SAMPLES_X: usize = 17;
/// Rows of Reference's anti-aliasing grid (see [`SAMPLES_X`]).
pub const SAMPLES_Y: usize = 15;

/// Most crossings one sample row of [`Rasterizer::render_into`]'s sampled mode evaluates; a
/// hostile row past it falls back to exact area coverage.
const MAX_SAMPLE_ROW_EDGES: usize = 1 << 16;

impl Rasterizer {
    /// Empty rasterizer (renders nothing, or everything when `inverted`: the final result is
    /// inverted).
    pub fn new(inverted: bool) -> Self {
        Rasterizer { inverted, union_only: true, ..Default::default() }
    }

    /// Adds a component made of closed polygons (open input is closed implicitly).
    pub fn add_component(&mut self, polys: &[Vec<(f64, f64)>], op: PathOp, rule: FillRule) {
        self.push_component(polys, op, rule);
        self.sort_edges();
    }

    /// Restores the `y0` order of the edges after [`Self::push_component`]. The sort is stable,
    /// so sorting once after many components orders the edges exactly like sorting after each.
    pub(crate) fn sort_edges(&mut self) {
        self.edges.sort_by(|a, b| a.y0.total_cmp(&b.y0));
    }

    /// [`Self::add_component`] without restoring the edge order: callers adding many components
    /// sort once at the end with [`Self::sort_edges`].
    pub(crate) fn push_component(&mut self, polys: &[Vec<(f64, f64)>], op: PathOp, rule: FillRule) {
        let comp = self.comps.len() as u32;
        self.comps.push(Component { op, rule });
        if op != PathOp::Combine && comp != 0 {
            self.union_only = false;
        }
        for poly in polys {
            let n = poly.len();
            if n < 2 {
                continue;
            }
            for i in 0..n {
                let (a, b) = (poly[i], poly[(i + 1) % n]);
                if !(a.0.is_finite() && a.1.is_finite() && b.0.is_finite() && b.1.is_finite()) {
                    continue;
                }
                // Far beyond any pixel rectangle; keeps edge arithmetic from overflowing.
                let clamp = |p: (f64, f64)| (p.0.clamp(-COORD_LIMIT, COORD_LIMIT), p.1.clamp(-COORD_LIMIT, COORD_LIMIT));
                let (a, b) = (clamp(a), clamp(b));
                self.bounds = Some(match self.bounds {
                    None => (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)),
                    Some(bb) => (bb.0.min(a.0.min(b.0)), bb.1.min(a.1.min(b.1)), bb.2.max(a.0.max(b.0)), bb.3.max(a.1.max(b.1))),
                });
                if a.1 == b.1 {
                    continue;
                }
                let (p, q, dir) = if a.1 < b.1 { (a, b, 1) } else { (b, a, -1) };
                let dxdy = (q.0 - p.0) / (q.1 - p.1);
                // Only a vanishingly short edge has an infinite slope once clamped: like a
                // horizontal edge it covers no area, and it would turn coverage into NaN.
                if !dxdy.is_finite() {
                    continue;
                }
                self.edges.push(Edge { x0: p.0, y0: p.1, y1: q.1, dir, comp, dxdy });
            }
        }
    }

    /// Pixel bounds of everything that may be covered (`None` = nothing; the whole plane
    /// when inverted is reported as `None` too — callers clip to their own area). The upper
    /// edge is clipped to `i32::MAX`, the largest representable exclusive rectangle edge.
    pub fn pixel_bounds(&self) -> Option<Rect> {
        if self.inverted {
            return None;
        }
        let (x0, y0, x1, y1) = self.bounds?;
        let r = Rect::new(x0.floor() as i32, y0.floor() as i32, (x1.ceil() as i32).saturating_add(1), (y1.ceil() as i32).saturating_add(1));
        (!r.is_empty()).then_some(r)
    }

    pub fn is_inverted(&self) -> bool {
        self.inverted
    }

    /// Renders coverage by point sampling, as Reference does ([`SAMPLES_X`]): for vector masks
    /// and shapes. The edges' ends are held to 1/4096 px, which settles a sample lying on an
    /// edge as Reference does for a path stored a hair off it (edges at 20.1 … 20.75 of a
    /// pixel: all as Reference; at 20.9 one sample row off, as with every grid tried).
    pub fn sampled(mut self) -> Self {
        self.sampled = true;
        let q = |v: f64| (v * 4096.0).round() / 4096.0;
        for e in &mut self.edges {
            let (x1, y0, y1) = (e.x_at(e.y1), q(e.y0), q(e.y1));
            let x0 = q(e.x0);
            let x1 = q(x1);
            e.x0 = x0;
            e.y0 = y0;
            e.y1 = y1;
            e.dxdy = if y1 > y0 { (x1 - x0) / (y1 - y0) } else { 0.0 };
        }
        self.edges.retain(|e| e.y1 > e.y0);
        self.edges.sort_by(|a, b| a.y0.total_cmp(&b.y0));
        self
    }

    /// Whether the combined shape is inside given per-component winding numbers.
    #[inline]
    fn inside(&self, wind: &[i32], union_count: i32) -> bool {
        if self.union_only {
            return (union_count > 0) ^ self.inverted;
        }
        let mut acc = false;
        for (i, c) in self.comps.iter().enumerate() {
            let v = match c.rule {
                FillRule::NonZero => wind[i] != 0,
                FillRule::EvenOdd => wind[i] & 1 != 0,
            };
            // Photoshop applies the first component as "combine".
            let op = if i == 0 { PathOp::Combine } else { c.op };
            acc = match op {
                // A joined component (only reachable when built by hand) combines.
                PathOp::Combine | PathOp::Join => acc | v,
                PathOp::Subtract => acc & !v,
                PathOp::Intersect => acc & v,
                PathOp::Exclude => acc ^ v,
            };
        }
        acc ^ self.inverted
    }

    fn comp_inside(&self, comp: usize, w: i32) -> bool {
        match self.comps[comp].rule {
            FillRule::NonZero => w != 0,
            FillRule::EvenOdd => w & 1 != 0,
        }
    }

    /// Coverage (`0..=1`) of every pixel of `rect`, row-major. Rows are rendered in parallel
    /// strips on native targets.
    pub fn render(&self, rect: Rect) -> Vec<f32> {
        let w = rect.width() as usize;
        let h = rect.height() as usize;
        let mut out = vec![0.0f32; w * h];
        if w == 0 || h == 0 {
            return out;
        }
        #[cfg(not(target_arch = "wasm32"))]
        const STRIP: usize = 32;
        #[cfg(not(target_arch = "wasm32"))]
        if h > STRIP && w * h > 64 * 1024 {
            use rayon::prelude::*;
            out.par_chunks_mut(w * STRIP).enumerate().for_each(|(i, chunk)| {
                let y0 = rect.y0 + (i * STRIP) as i32;
                let rows = chunk.len() / w;
                self.render_into(Rect::new(rect.x0, y0, rect.x1, y0 + rows as i32), chunk);
            });
            return out;
        }
        self.render_into(rect, &mut out);
        out
    }

    /// Renders `rect` into `out` (`rect.width() * rect.height()` values), sequentially.
    pub fn render_into(&self, rect: Rect, out: &mut [f32]) {
        if self.sampled {
            self.render_sampled_into(rect, out);
            return;
        }
        self.render_exact_into(rect, out);
    }

    /// [`Self::render_into`] by point sampling ([`SAMPLES_X`] × [`SAMPLES_Y`] per pixel): each
    /// sample row's crossings, sorted, give the inside spans (the components folded as
    /// [`Self::inside`] does), and each span counts the sample columns it holds. A row with more
    /// crossings than [`MAX_SAMPLE_ROW_EDGES`] is rendered exactly instead.
    fn render_sampled_into(&self, rect: Rect, out: &mut [f32]) {
        let w = rect.width() as usize;
        if w == 0 {
            return;
        }
        let (sx, sy) = (SAMPLES_X as f64, SAMPLES_Y as f64);
        let total_samples = (w * SAMPLES_X) as i64;
        let x0 = f64::from(rect.x0);
        let mut active: Vec<usize> = Vec::new();
        let mut crossings: Vec<(f64, u32, i32)> = Vec::new();
        let mut wind = vec![0i32; self.comps.len()];
        let mut count = vec![0u32; w];
        let mut full = vec![0i32; w + 1];
        let top = f64::from(rect.y0);
        let mut next = self.edges.partition_point(|e| e.y0 < top);
        active.extend((0..next).filter(|&i| self.edges[i].y1 > top));
        for (row, y) in (rect.y0..rect.y1).enumerate() {
            let (ya, yb) = (f64::from(y), f64::from(y) + 1.0);
            active.retain(|&i| self.edges[i].y1 > ya);
            while next < self.edges.len() && self.edges[next].y0 < yb {
                if self.edges[next].y1 > ya {
                    active.push(next);
                }
                next += 1;
            }
            let Some(row_out) = out.get_mut(row * w..(row + 1) * w) else { return };
            if active.len() > MAX_SAMPLE_ROW_EDGES {
                self.render_exact_into(Rect::new(rect.x0, y, rect.x1, y + 1), row_out);
                continue;
            }
            count.iter_mut().for_each(|c| *c = 0);
            full.iter_mut().for_each(|c| *c = 0);
            // Samples [sa, sb) of the row (sample i sits at x0 + (i + ½) / SAMPLES_X).
            let mut add = |sa: i64, sb: i64| {
                let (sa, sb) = (sa.clamp(0, total_samples), sb.clamp(0, total_samples));
                if sb <= sa {
                    return;
                }
                let n = SAMPLES_X as i64;
                let (pa, pb) = ((sa / n) as usize, (sb / n) as usize);
                if pa == pb {
                    count[pa] += (sb - sa) as u32;
                    return;
                }
                count[pa] += (n * (pa as i64 + 1) - sa) as u32;
                full[pa + 1] += 1;
                full[pb] -= 1;
                if pb < w {
                    count[pb] += (sb - n * pb as i64) as u32;
                }
            };
            // First sample at or right of `x`, and one past the last at or left of it: a span
            // takes the samples on both its ends (Reference: a fill's edges at 20.5 and 180.5
            // both take the sample column there).
            let index = |x: f64| -> i64 {
                let v = ((x - x0) * sx - 0.5).floor() + 1.0;
                if v.is_nan() { 0 } else { v.clamp(-1.0, total_samples as f64 + 1.0) as i64 }
            };
            let end = |x: f64| -> i64 {
                let v = ((x - x0) * sx - 0.5).floor() + 1.0;
                if v.is_nan() { 0 } else { v.clamp(-1.0, total_samples as f64 + 1.0) as i64 }
            };
            for j in 0..SAMPLES_Y {
                let ys = ya + (j as f64 + 0.5) / sy;
                crossings.clear();
                for &i in &active {
                    let e = &self.edges[i];
                    // A sample on an edge counts below it (Reference: a top edge at 30.1 leaves the
                    // sample row at 30.1 out, a bottom edge at 170.1 takes it).
                    if e.y0 < ys && ys <= e.y1 {
                        crossings.push((e.x_at(ys), e.comp, e.dir));
                    }
                }
                crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                wind.iter_mut().for_each(|v| *v = 0);
                let mut union_count = 0i32;
                let mut from = i64::MIN;
                if self.inside(&wind, union_count) {
                    from = 0;
                }
                for &(x, comp, dir) in &crossings {
                    let was = from != i64::MIN;
                    let ci = comp as usize;
                    let before = self.comp_inside(ci, wind[ci]);
                    wind[ci] += dir;
                    let after = self.comp_inside(ci, wind[ci]);
                    if before != after {
                        union_count += if after { 1 } else { -1 };
                    }
                    let now = self.inside(&wind, union_count);
                    if now && !was {
                        from = index(x);
                    } else if !now && was {
                        add(from, end(x));
                        from = i64::MIN;
                    }
                }
                if from != i64::MIN {
                    add(from, total_samples);
                }
            }
            let mut run = 0i32;
            let tot = (SAMPLES_X * SAMPLES_Y) as f32;
            for (k, o) in row_out.iter_mut().enumerate() {
                run += full[k];
                let c = count[k] as i64 + i64::from(run) * SAMPLES_X as i64;
                *o = (c as f32 / tot).min(1.0);
            }
        }
    }

    /// [`Self::render_into`] by exact area coverage.
    fn render_exact_into(&self, rect: Rect, out: &mut [f32]) {
        let w = rect.width() as usize;
        let mut st = RowState::new(self.comps.len(), w);
        // Edges are sorted by y0; `next` is the first edge not yet activated.
        let top = f64::from(rect.y0);
        let mut next = self.edges.partition_point(|e| e.y0 < top);
        st.active.extend((0..next).filter(|&i| self.edges[i].y1 > top));
        for (row, y) in (rect.y0..rect.y1).enumerate() {
            let (ya, yb) = (f64::from(y), f64::from(y) + 1.0);
            st.active.retain(|&i| self.edges[i].y1 > ya);
            while next < self.edges.len() && self.edges[next].y0 < yb {
                if self.edges[next].y1 > ya {
                    st.active.push(next);
                }
                next += 1;
            }
            let acc = &mut st.acc;
            acc.iter_mut().for_each(|v| *v = 0.0);
            if st.active.is_empty() {
                if self.inverted {
                    out[row * w..(row + 1) * w].iter_mut().for_each(|v| *v = 1.0);
                } else {
                    out[row * w..(row + 1) * w].iter_mut().for_each(|v| *v = 0.0);
                }
                continue;
            }
            // Sub-band boundaries: the row edges plus every edge endpoint inside the row.
            st.cuts.clear();
            st.cuts.push(ya);
            st.cuts.push(yb);
            for &i in &st.active {
                let e = &self.edges[i];
                if e.y0 > ya && e.y0 < yb {
                    st.cuts.push(e.y0);
                }
                if e.y1 > ya && e.y1 < yb {
                    st.cuts.push(e.y1);
                }
            }
            st.cuts.sort_by(f64::total_cmp);
            st.cuts.dedup();
            let max_cuts = (MAX_ROW_BAND_WORK / st.active.len().max(1)).max(MAX_ROW_CUTS);
            if st.cuts.len() > max_cuts {
                let step = (st.cuts.len() - 1).div_ceil(max_cuts - 1);
                let last = st.cuts.last().copied();
                let mut thinned: Vec<f64> = st.cuts.iter().step_by(step).copied().collect();
                if thinned.last().copied() != last
                    && let Some(l) = last
                {
                    thinned.push(l);
                }
                st.cuts = thinned;
            }
            // Edges overlapping the current sub-band: a sliding window over the active edges by
            // their top, so each band looks only at the edges that can reach it.
            st.active.sort_unstable_by(|&a, &b| self.edges[a].y0.total_cmp(&self.edges[b].y0));
            st.sub_active.clear();
            st.work = 0;
            let mut next_sub = 0usize;
            let cuts = std::mem::take(&mut st.cuts);
            for c in cuts.windows(2) {
                let (a, b) = (c[0], c[1]);
                while let Some(&ei) = st.active.get(next_sub)
                    && self.edges[ei].y0 < b
                {
                    if self.edges[ei].y1 > a {
                        st.sub_active.push(ei);
                    }
                    next_sub += 1;
                }
                st.sub_active.retain(|&ei| self.edges[ei].y1 > a);
                self.band(a, b, rect.x0, &mut st, 0);
            }
            st.cuts = cuts;
            let row_out = &mut out[row * w..(row + 1) * w];
            let mut sum = 0.0f32;
            for (o, a) in row_out.iter_mut().zip(st.acc.iter()) {
                sum += *a;
                // Opposite boundaries don't cancel exactly in f32, leaving ~1e-7 just past a
                // shape's right edge; that residue would count as content (#2537). Snap it (and
                // a NaN) to 0.
                *o = if sum >= RESIDUE { sum.min(1.0) } else { 0.0 };
            }
        }
    }

    /// Accumulates the sub-band `[a, b)` of the current row.
    fn band(&self, a: f64, b: f64, x0: i32, st: &mut RowState, depth: u32) {
        if b - a <= 1e-12 {
            return;
        }
        st.band.clear();
        let mid = 0.5 * (a + b);
        for &i in &st.sub_active {
            let e = &self.edges[i];
            if e.y0 <= mid && e.y1 >= mid {
                let (xa, xb) = (e.x_at(a), e.x_at(b));
                st.band.push(BandEdge { xa, xb, xm: 0.5 * (xa + xb), idx: i as u32 });
            }
        }
        st.work = st.work.saturating_add(st.band.len());
        if st.band.is_empty() {
            if self.inverted {
                add_full(&mut st.acc, b - a);
            }
            return;
        }
        st.band.sort_by(|p, q| p.xm.total_cmp(&q.xm));
        // An inversion of the order at the band's top or bottom means two edges cross inside
        // it: split there so the order is constant in every piece.
        if depth < 24 && st.work < MAX_ROW_EDGE_WORK {
            for k in 1..st.band.len() {
                let (p, q) = (st.band[k - 1], st.band[k]);
                let top = p.xa - q.xa;
                let bot = p.xb - q.xb;
                if top > 1e-9 || bot > 1e-9 {
                    // Crossing where (p - q)(y) = 0, linear in y over the band.
                    let t = if (top - bot).abs() > 1e-15 { top / (top - bot) } else { 0.5 };
                    let y = a + (b - a) * t.clamp(0.0, 1.0);
                    let y = if y <= a + 1e-9 || y >= b - 1e-9 { mid } else { y };
                    self.band(a, y, x0, st, depth + 1);
                    self.band(y, b, x0, st, depth + 1);
                    return;
                }
            }
        }
        st.wind.iter_mut().for_each(|w| *w = 0);
        let mut union_count = 0i32;
        let mut inside = self.inverted;
        if inside {
            add_full(&mut st.acc, b - a);
        }
        let n = st.band.len();
        for k in 0..n {
            let be = st.band[k];
            let e = &self.edges[be.idx as usize];
            let c = e.comp as usize;
            if self.union_only {
                let was = self.comp_inside(c, st.wind[c]);
                st.wind[c] += e.dir;
                let now = self.comp_inside(c, st.wind[c]);
                union_count += i32::from(now) - i32::from(was);
            } else {
                st.wind[c] += e.dir;
            }
            let now = self.inside(&st.wind, union_count);
            if now != inside {
                let w = if now { 1.0 } else { -1.0 };
                draw(&mut st.acc, x0, be.xa, a, be.xb, b, w);
                inside = now;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BandEdge {
    xa: f64,
    xb: f64,
    xm: f64,
    idx: u32,
}

struct RowState {
    active: Vec<usize>,
    /// The active edges overlapping the current sub-band.
    sub_active: Vec<usize>,
    cuts: Vec<f64>,
    band: Vec<BandEdge>,
    wind: Vec<i32>,
    /// Cell accumulator: `width + 1` cells (the extra one absorbs spill-over).
    acc: Vec<f32>,
    /// Edges evaluated in the current row (see `MAX_ROW_EDGE_WORK`).
    work: usize,
}

impl RowState {
    fn new(comps: usize, width: usize) -> Self {
        RowState {
            active: Vec::new(),
            sub_active: Vec::new(),
            cuts: Vec::new(),
            band: Vec::new(),
            wind: vec![0; comps.max(1)],
            acc: vec![0.0; width + 1],
            work: 0,
        }
    }
}

/// Coverage `h` over the whole row (a boundary left of the rectangle).
#[inline]
fn add_full(acc: &mut [f32], h: f64) {
    acc[0] += h as f32;
}

/// Adds `w` × the area to the right of the segment `(xa, ya) → (xb, yb)` (`ya < yb`, both inside
/// one pixel row) to the cell accumulator whose cell 0 is column `x0`.
fn draw(acc: &mut [f32], x0: i32, xa: f64, ya: f64, xb: f64, yb: f64, w: f64) {
    let width = (acc.len() - 1) as f64;
    let left = f64::from(x0);
    // Work in rectangle-relative x.
    let (mut ua, mut ub) = (xa - left, xb - left);
    let dy = yb - ya;
    if dy <= 0.0 {
        return;
    }
    // Order by x; the vertical extent per unit x is what matters.
    if ua > ub {
        std::mem::swap(&mut ua, &mut ub);
    }
    let dx = ub - ua;
    let h_of = |u0: f64, u1: f64| if dx > 1e-12 { dy * (u1 - u0) / dx } else { dy };
    // Part left of the rectangle: full coverage of every column.
    if ua < 0.0 {
        let cut = ub.min(0.0);
        acc[0] += (w * h_of(ua, cut)) as f32;
        if ub <= 0.0 {
            return;
        }
        ua = 0.0;
    }
    if ua >= width {
        return;
    }
    let end = ub.min(width);
    if dx <= 1e-12 {
        let c = ua.floor();
        let f = ua - c;
        let ci = c as usize;
        acc[ci] += (w * dy * (1.0 - f)) as f32;
        acc[ci + 1] += (w * dy * f) as f32;
        return;
    }
    let mut u = ua;
    while u < end {
        let c = u.floor();
        let v = (c + 1.0).min(end);
        let h = h_of(u, v);
        let m = 0.5 * (u + v) - c;
        let ci = c as usize;
        acc[ci] += (w * h * (1.0 - m)) as f32;
        acc[ci + 1] += (w * h * m) as f32;
        if v <= u {
            break;
        }
        u = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coverage_surface;
    use photosplice_color::PixelFormat;

    fn square(x: f64, y: f64, s: f64) -> Vec<(f64, f64)> {
        vec![(x, y), (x + s, y), (x + s, y + s), (x, y + s)]
    }

    fn sum(v: &[f32]) -> f64 {
        v.iter().map(|x| f64::from(*x)).sum()
    }

    #[test]
    fn axis_aligned_square_exact() {
        let mut r = Rasterizer::new(false);
        r.add_component(&[square(2.25, 3.5, 4.0)], PathOp::Combine, FillRule::NonZero);
        let c = r.render(Rect::new(0, 0, 10, 10));
        assert!((sum(&c) - 16.0).abs() < 1e-4);
        assert!((c[3 * 10 + 2] - 0.75 * 0.5).abs() < 1e-5);
        assert!((c[5 * 10 + 4] - 1.0).abs() < 1e-6);
        assert_eq!(c[0], 0.0);
    }

    #[test]
    fn clipped_rect_matches_full_render() {
        let mut r = Rasterizer::new(false);
        r.add_component(&[vec![(1.3, 0.7), (17.9, 5.2), (8.1, 19.6)]], PathOp::Combine, FillRule::NonZero);
        let full = r.render(Rect::new(0, 0, 20, 20));
        let part = r.render(Rect::new(7, 4, 13, 15));
        for y in 4..15 {
            for x in 7..13 {
                let a = full[y * 20 + x];
                let b = part[(y - 4) * 6 + (x - 7)];
                assert!((a - b).abs() < 1e-5, "{x},{y}: {a} vs {b}");
            }
        }
        // Triangle area by the shoelace formula.
        let area = 0.5 * ((17.9f64 - 1.3) * (19.6 - 0.7) - (8.1 - 1.3) * (5.2 - 0.7)).abs();
        assert!((sum(&full) - area).abs() < 1e-3);
    }

    #[test]
    fn inverted_empty_is_full() {
        let r = Rasterizer::new(true);
        assert!(r.render(Rect::new(0, 0, 4, 4)).iter().all(|v| *v == 1.0));
    }

    #[test]
    fn huge_finite_coordinates_keep_edges_finite() {
        // The diagonal runs from far left of row 3 to far right of row 4, crossing x = 0 at
        // y = 4: row 3 is outside the triangle on the canvas, row 4 inside. Its slope used to
        // overflow to infinity, and the NaN it gave at the edge's top dropped that boundary,
        // filling row 3 (#5195).
        let mut r = Rasterizer::new(false);
        r.add_component(&[vec![(-1e308, 3.0), (1e308, 5.0), (-1e308, 5.0)]], PathOp::Combine, FillRule::NonZero);
        let c = r.render(Rect::new(0, 0, 10, 8));
        assert!(c.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
        for (y, row) in c.chunks(10).enumerate() {
            let expect = if y == 4 { 1.0 } else { 0.0 };
            assert!(row.iter().all(|v| (v - expect).abs() < 1e-3), "row {y}: {row:?}");
        }
    }

    #[test]
    fn sorting_edges_once_matches_sorting_per_component() {
        // Components sharing top rows (tied `y0`s) and a subtraction: one stable sort at the end
        // gives the exact edge order (and so the exact bits) of a sort after every component.
        let comps = [
            (vec![square(1.0, 1.0, 6.0), vec![(2.5, 1.0), (9.0, 4.0), (3.0, 8.5)]], PathOp::Combine, FillRule::NonZero),
            (vec![square(3.0, 1.0, 2.5)], PathOp::Subtract, FillRule::EvenOdd),
            (vec![vec![(0.5, 1.0), (8.0, 1.0), (4.2, 7.7)]], PathOp::Exclude, FillRule::NonZero),
        ];
        let (mut each, mut once) = (Rasterizer::new(false), Rasterizer::new(false));
        for (polys, op, rule) in &comps {
            each.add_component(polys, *op, *rule);
            once.push_component(polys, *op, *rule);
        }
        once.sort_edges();
        let rect = Rect::new(0, 0, 10, 10);
        let (a, b) = (each.render(rect), once.render(rect));
        assert!(a.iter().zip(&b).all(|(p, q)| p.to_bits() == q.to_bits()));
        assert!(sum(&a) > 1.0);
    }

    #[test]
    fn pixel_bounds_clip_upper_edge_at_i32_max() {
        let mut r = Rasterizer::new(false);
        let max = f64::from(i32::MAX);
        r.add_component(&[square(max - 2.0, max - 2.0, 4.0)], PathOp::Combine, FillRule::NonZero);

        assert_eq!(r.pixel_bounds(), Some(Rect::new(i32::MAX - 2, i32::MAX - 2, i32::MAX, i32::MAX)));

        // Raster work clipped to a normal document area stays empty and does not use the
        // extreme bounds as an allocation size.
        let clipped = coverage_surface(&r, PixelFormat::GRAY8, Rect::new(0, 0, 8, 8));
        assert_eq!(clipped.tile_count(), 0);
    }

    #[test]
    fn pixel_bounds_beyond_i32_max_are_empty() {
        let mut r = Rasterizer::new(false);
        let max = f64::from(i32::MAX);
        r.add_component(&[square(max + 10.0, max + 10.0, 4.0)], PathOp::Combine, FillRule::NonZero);

        assert_eq!(r.pixel_bounds(), None);
    }

    #[test]
    fn pixel_bounds_keep_normal_boundary_rounding() {
        let mut r = Rasterizer::new(false);
        r.add_component(&[square(1.0, 2.0, 3.0)], PathOp::Combine, FillRule::NonZero);

        assert_eq!(r.pixel_bounds(), Some(Rect::new(1, 2, 5, 6)));
    }

    #[test]
    fn many_short_segments_in_single_row_complete_quickly() {
        let mut r = Rasterizer::new(false);
        let n = 4000;
        let mut poly = Vec::with_capacity(n * 2);
        for i in 0..n {
            let y = 0.01 + 0.98 * (i as f64 / n as f64);
            let x = if i % 2 == 0 { 1.0 } else { 3.0 };
            poly.push((x, y));
        }
        poly.push((5.0, 0.99));
        poly.push((5.0, 0.01));
        r.add_component(&[poly], PathOp::Combine, FillRule::NonZero);

        let cov = r.render(Rect::new(0, 0, 8, 2));
        assert_eq!(cov.len(), 16);
        assert!(cov.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
    }

    #[test]
    fn dense_rows_under_the_work_bound_keep_exact_coverage() {
        // 300 half-pixel-wide bars, each at its own height inside row 0: 600 cuts in one row,
        // past the cut floor but far under the work bound, so every bar keeps its exact area.
        let mut r = Rasterizer::new(false);
        let bar = |k: u32| {
            let (x, y, h) = (f64::from(k) * 2.0 + 0.25, 0.02 + f64::from(k) * 0.001, 0.2 + f64::from(k % 5) * 0.1);
            (vec![(x, y), (x + 0.5, y), (x + 0.5, y + h), (x, y + h)], 0.5 * h)
        };
        let bars: Vec<Vec<(f64, f64)>> = (0..300).map(|k| bar(k).0).collect();
        r.add_component(&bars, PathOp::Combine, FillRule::NonZero);
        let cov = r.render(Rect::new(0, 0, 600, 1));
        for k in 0..300u32 {
            let i = k as usize * 2;
            assert!((f64::from(cov[i]) - bar(k).1).abs() < 5e-5, "bar {k}: {} != {}", cov[i], bar(k).1);
            assert!(cov[i + 1].abs() < 5e-5, "gap {k}: {}", cov[i + 1]);
        }
    }
}
