//! Type on a path on the canvas, as Reference shows it to the path selection tools: with Path
//! Selection or Direct Selection on a path type layer, its path is drawn with an X where the text
//! starts and an O where it ends. Dragging the X or the type slides the start along the path,
//! dragging the O moves the end, and dragging the type across the path flips it to the other
//! side. Each drag runs `type.setPathRange` as it goes, coalesced into one history step.

use egui::{Color32, Modifiers, Pos2, Stroke};
use photosplice_doc::text::TextPath;
use photosplice_doc::{Affine, LayerContent};
use photosplice_geom::Point;
use photosplice_text::path::{PathSampler, layer_path};

use crate::PhotospliceApp;
use crate::canvas::ToolEvent;
use crate::state::Tool;

/// Screen points within which a press takes the X or the O.
const MARK_GRAB: f64 = 7.0;
/// Screen points from the path within which a press takes the type.
const PATH_GRAB: f64 = 8.0;
/// Screen points past the path the pointer must go before the type flips to that side.
const FLIP_PAST: f64 = 3.0;

/// What a press took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grab {
    /// The X: the start.
    Start,
    /// The O: the end.
    End,
    /// The type itself: the start, and across the path the side.
    Type,
}

/// A path type drag in progress.
#[derive(Clone, Debug, PartialEq)]
pub struct Drag {
    layer: u64,
    grab: Grab,
    /// Arc length (px) under the press, and the start, end and side then.
    pressed: f32,
    start: f32,
    end: Option<f32>,
    below: bool,
    /// The coalescing key of the drag's history step.
    key: String,
    /// The start, end and side last sent.
    sent: (f32, Option<f32>, bool),
}

/// The active layer's path type, as the tools see it.
struct Target {
    layer: u64,
    path: TextPath,
    sampler: PathSampler,
    /// Text space → document.
    to_doc: Affine,
    /// Document → text space.
    to_text: Affine,
    len: f32,
}

impl Target {
    fn start(&self) -> f32 {
        if self.path.start.is_finite() { self.path.start * self.len } else { 0.0 }
    }

    /// The end (px along the path), the path's end or a turn past the start when unset.
    fn end(&self) -> f32 {
        let start = self.start();
        match self.path.end.filter(|e| e.is_finite()) {
            Some(e) => e * self.len,
            None if self.path.closed => start + self.len,
            None => self.len,
        }
    }

    /// The document point at arc length `s`.
    fn doc_at(&self, s: f32) -> Option<[f64; 2]> {
        let (q, _) = self.sampler.at(s)?;
        let d = self.to_doc.apply(Point::new(f64::from(q[0]), f64::from(q[1])));
        (d.x.is_finite() && d.y.is_finite()).then_some([d.x, d.y])
    }

    /// The arc length nearest document point `p`, its distance there in document px, and the
    /// side of the path `p` is on (`true`: below, in the path's direction).
    fn project(&self, p: [f64; 2]) -> Option<(f32, f64, bool)> {
        let q = self.to_text.apply(Point::new(p[0], p[1]));
        let (s, _) = self.sampler.project(q.x as f32, q.y as f32)?;
        let (on, tan) = self.sampler.at(s)?;
        let cross = f64::from(tan[0]) * (q.y - f64::from(on[1])) - f64::from(tan[1]) * (q.x - f64::from(on[0]));
        let d = self.doc_at(s)?;
        Some((s, (d[0] - p[0]).hypot(d[1] - p[1]), cross > 0.0))
    }
}

/// Do the marks show with the current tool?
fn shows(app: &PhotospliceApp) -> bool {
    app.ui.transform.is_none() && matches!(app.ui.tool, Tool::PathSelection | Tool::DirectSelection)
}

fn target(app: &PhotospliceApp) -> Option<Target> {
    if !shows(app) {
        return None;
    }
    let st = app.session.active()?;
    let l = st.doc.layer(st.active_layer?)?;
    if !l.visible {
        return None;
    }
    let LayerContent::Text(t) = &l.content else { return None };
    let path = layer_path(t)?;
    let sampler = PathSampler::new(&path)?;
    let len = sampler.length();
    let to_text = t.transform.inverse()?;
    (len > 0.0 && len.is_finite()).then_some(Target { layer: l.id.0, path, sampler, to_doc: t.transform, to_text, len })
}

fn zoom(app: &PhotospliceApp) -> f64 {
    f64::from(app.point_zoom().max(0.01))
}

/// What a press at document point `p` would take.
fn hit(app: &PhotospliceApp, t: &Target, p: [f64; 2]) -> Option<Grab> {
    let z = zoom(app);
    let near = |s: f32| t.doc_at(s).map(|q| (q[0] - p[0]).hypot(q[1] - p[1]) * z);
    let (xs, os) = (near(t.start()), near(t.end()));
    let best =
        [(Grab::Start, xs), (Grab::End, os)].into_iter().filter_map(|(g, d)| d.filter(|d| *d <= MARK_GRAB).map(|d| (g, d))).min_by(|a, b| a.1.total_cmp(&b.1));
    if let Some((g, _)) = best {
        return Some(g);
    }
    let (_, dist, _) = t.project(p)?;
    (dist * z <= PATH_GRAB || over_type(app, t, p)).then_some(Grab::Type)
}

/// Is document point `p` over the type's pixels' bounds?
fn over_type(app: &PhotospliceApp, t: &Target, p: [f64; 2]) -> bool {
    let Some(st) = app.session.active() else { return false };
    let Some(LayerContent::Text(text)) = st.doc.layer(photosplice_doc::LayerId(t.layer)).map(|l| &l.content) else { return false };
    let Some(r) = text.cache.as_ref().map(|c| c.content_bounds()) else { return false };
    let (x, y) = (p[0].floor(), p[1].floor());
    r.x1 > r.x0 && x >= f64::from(r.x0) && x < f64::from(r.x1) && y >= f64::from(r.y0) && y < f64::from(r.y1)
}

/// Is the pointer over the X, the O or the type, or dragging one? The canvas then shows the
/// type cursor.
pub fn hovers(app: &PhotospliceApp, p: [f64; 2]) -> bool {
    app.ui.type_path.is_some() || target(app).is_some_and(|t| hit(app, &t, p).is_some())
}

/// The start, end and side a drag at document point `p` asks for.
fn dragged(d: &Drag, t: &Target, p: [f64; 2], z: f64) -> Option<(f32, Option<f32>, bool)> {
    let (s, dist, side) = t.project(p)?;
    let len = t.len;
    // Along the path by the pointer's move; a closed path wraps the shortest way round.
    let mut delta = s - d.pressed;
    if t.path.closed {
        delta = (delta + len / 2.0).rem_euclid(len) - len / 2.0;
    }
    Some(match d.grab {
        Grab::Start | Grab::Type => {
            // The type goes to the side of the path the pointer is past.
            let below = if d.grab == Grab::Type && dist * z > FLIP_PAST { side } else { d.below };
            (d.start + delta, d.end, below)
        }
        Grab::End => {
            let from = d.end.unwrap_or(if t.path.closed { d.start + len } else { len });
            (d.start, Some(from + delta), d.below)
        }
    })
}

/// Canvas pointer events for path type; false when the event is not theirs.
pub fn pointer(app: &mut PhotospliceApp, ev: ToolEvent, mods: Modifiers) -> bool {
    match ev {
        ToolEvent::Down { x, y, .. } => {
            if mods.command || mods.shift {
                return false;
            }
            let Some(t) = target(app) else { return false };
            let Some(grab) = hit(app, &t, [x, y]) else { return false };
            let Some((pressed, ..)) = t.project([x, y]) else { return false };
            let (start, end, below) = (t.start(), t.path.end.filter(|e| e.is_finite()).map(|e| e * t.len), t.path.below);
            let key = format!("type-path-{}", app.ui.alloc_id());
            app.ui.type_path = Some(Drag { layer: t.layer, grab, pressed, start, end, below, key, sent: (start, end, below) });
            app.prefs_rt.snap = None;
            app.prefs_rt.snap_lines.clear();
            true
        }
        ToolEvent::Move { x, y, .. } => {
            let Some(d) = app.ui.type_path.clone() else { return false };
            let Some(t) = target(app).filter(|t| t.layer == d.layer) else { return true };
            let Some(now) = dragged(&d, &t, [x, y], zoom(app)) else { return true };
            let moved = (now.0 - d.sent.0).abs() * zoom(app) as f32 >= 0.5
                || now.2 != d.sent.2
                || match (now.1, d.sent.1) {
                    (Some(a), Some(b)) => (a - b).abs() * zoom(app) as f32 >= 0.5,
                    (a, b) => a.is_some() != b.is_some(),
                };
            if moved {
                let r = app.run("type.setPathRange", serde_json::json!({"layer": d.layer, "start": now.0, "end": now.1, "flip": now.2, "coalesce": d.key}));
                match r {
                    Ok(_) => {
                        if let Some(drag) = app.ui.type_path.as_mut() {
                            drag.sent = now;
                        }
                    }
                    Err(e) => {
                        app.ui.status = e;
                        app.ui.status_error = true;
                        app.ui.type_path = None;
                    }
                }
            }
            true
        }
        ToolEvent::Up { x, y } => {
            if app.ui.type_path.is_none() {
                return false;
            }
            pointer(app, ToolEvent::Move { x, y, pressure: 1.0 }, mods);
            app.ui.type_path = None;
            true
        }
    }
}

/// The path of the active path type layer, its X where the text starts and its O where it ends.
pub fn draw(app: &PhotospliceApp, painter: &egui::Painter, to_scr: &dyn Fn([f64; 2]) -> Pos2, accent: Color32) {
    let Some(t) = target(app) else { return };
    let line: Vec<Pos2> = t
        .sampler
        .points()
        .iter()
        .filter_map(|q| {
            let d = t.to_doc.apply(Point::new(f64::from(q[0]), f64::from(q[1])));
            (d.x.is_finite() && d.y.is_finite()).then(|| to_scr([d.x, d.y]))
        })
        .collect();
    if line.len() >= 2 {
        painter.add(egui::Shape::line(line, Stroke::new(1.0, accent)));
    }
    let stroke = Stroke::new(1.5, accent);
    if let Some(p) = t.doc_at(t.start()).map(to_scr) {
        painter.circle(p, 4.5, Color32::WHITE, stroke);
        let r = 2.2;
        painter.line_segment([p + egui::vec2(-r, -r), p + egui::vec2(r, r)], stroke);
        painter.line_segment([p + egui::vec2(-r, r), p + egui::vec2(r, -r)], stroke);
    }
    if let Some(p) = t.doc_at(t.end()).map(to_scr) {
        painter.circle(p, 4.5, Color32::WHITE, stroke);
        painter.circle_stroke(p, 2.0, stroke);
    }
}

#[cfg(test)]
#[path = "type_path_ui_tests.rs"]
mod tests;
