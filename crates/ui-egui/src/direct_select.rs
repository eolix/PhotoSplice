//! Direct Selection tool (A, #790), the Convert Point tool, the Pens' ⌘/Ctrl (Direct Selection:
//! the Pen, Freeform Pen, Curvature Pen and the anchor point tools) and the Pen's ⌥/Alt (Convert
//! Point) modifiers, as in Photoshop. It edits the paths the canvas shows: the targeted vector
//! mask or the active shape layer's path, and the work path.
//!
//! * Click an anchor to select it (⇧ adds or removes, ⌥ selects its whole subpath), drag on empty
//!   canvas to marquee-select anchors, click empty canvas to deselect.
//! * Drag selected anchors to move them, a direction handle to turn it (a smooth point keeps its
//!   handles collinear; ⌥ breaks them apart), or a segment to bend it (straight segments move).
//!   ⇧ while dragging anchors locks the move to 45° steps. The arrow keys nudge the selected
//!   anchors 1 px (⇧ 10 px), one history step per press.
//! * Convert Point (the tool, or Pen + ⌥): click an anchor to make it a corner, drag from it to
//!   pull out smooth handles, drag a handle to move it alone. The tool selects the anchor it
//!   converts, so its handles show; a press on empty canvas or a segment does nothing.
//!
//! A drag previews with `photosplice_vector::edit` and commits once on release through the engine
//! (`path.moveAnchors`, `path.moveHandle`, `path.bendSegment`, `path.convertPoint`): one history
//! step per drag, and the same commands drive it over the control channel.

use egui::{Color32, Modifiers, Pos2};
use photosplice_doc::vector::Path;
use photosplice_geom::Point;
use photosplice_vector::edit::{self, Handle, Hit};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::PhotospliceApp;
use crate::canvas::ToolEvent;
use crate::state::Tool;

/// A path Direct Selection edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PathRef {
    Work,
    /// A layer's shape path, or its vector mask.
    Layer(u64),
    /// A saved path, by name, while the Paths panel selects it.
    Saved(String),
}

impl PathRef {
    /// The engine's target params for this path.
    pub(crate) fn params(&self) -> Value {
        match self {
            PathRef::Work => json!({"name": "work"}),
            PathRef::Layer(id) => json!({"name": "layer", "layer": id}),
            PathRef::Saved(name) => json!({"name": name}),
        }
    }
}

/// Direct Selection state: which anchors are selected and the drag in progress.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectSelection {
    /// The path whose anchors are selected.
    pub target: Option<PathRef>,
    /// Selected anchors as `[subpath, knot]`.
    pub anchors: Vec<[usize; 2]>,
    /// A clicked segment (`[subpath, knot]` it leaves): its two handles show.
    pub segment: Option<[usize; 2]>,
    #[serde(skip)]
    pub drag: Option<Drag>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Drag {
    /// Editing `target`: `base` is its path at the press, `preview` the edit so far.
    Edit { target: PathRef, base: Path, edit: Edit, start: [f64; 2], end: [f64; 2], preview: Option<Path> },
    /// Marquee-selecting anchors (⇧ adds to the selection).
    Marquee { start: [f64; 2], end: [f64; 2], add: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Anchors(Vec<[usize; 2]>),
    /// A handle, where it was at the press, and whether it moves alone (⌥).
    Handle([usize; 2], Handle, Point, bool),
    Segment([usize; 2], f64),
    /// Pen + ⌥ on an anchor: a click makes a corner, a drag pulls out smooth handles.
    Convert([usize; 2]),
    /// Pen + ⌥ on the point just placed: a drag pulls the handle the next segment leaves by
    /// alone, from the anchor; a click removes it (a corner on that side).
    Pull([usize; 2], Handle, Point),
}

impl Edit {
    /// The drag's end with ⇧ held: moving anchors locks to multiples of 45°, as in the reference
    /// (#5475).
    fn constrain(&self, start: [f64; 2], p: [f64; 2], shift: bool) -> [f64; 2] {
        if shift && matches!(self, Edit::Anchors(_)) { crate::stroke_constraint::snap45(start, p) } else { p }
    }

    /// The edit for a drag from `start` to `end`, as a command and its params (without target).
    fn command(&self, start: [f64; 2], end: [f64; 2]) -> (&'static str, Value) {
        let d = [end[0] - start[0], end[1] - start[1]];
        match self {
            Edit::Anchors(a) => ("path.moveAnchors", json!({"anchors": a, "move": d})),
            Edit::Handle([s, k], h, from, independent) => {
                ("path.moveHandle", json!({"subpath": s, "knot": k, "handle": h.name(), "to": [from.x + d[0], from.y + d[1]], "independent": independent}))
            }
            Edit::Segment([s, k], t) => ("path.bendSegment", json!({"subpath": s, "knot": k, "t": t, "move": d})),
            Edit::Convert([s, k]) => ("path.convertPoint", json!({"subpath": s, "knot": k, "out": end})),
            Edit::Pull(k, h, anchor) => Edit::Handle(*k, *h, *anchor, true).command(start, end),
        }
    }

    /// `base` edited as the command would: the drag preview.
    fn preview(&self, base: &Path, start: [f64; 2], end: [f64; 2]) -> Option<Path> {
        let d = [end[0] - start[0], end[1] - start[1]];
        let mut p = base.clone();
        match self {
            Edit::Anchors(a) => edit::move_anchors(&mut p, a, d),
            Edit::Handle(k, h, from, independent) => edit::move_handle(&mut p, *k, *h, Point::new(from.x + d[0], from.y + d[1]), *independent),
            Edit::Segment(k, t) => edit::bend_segment(&mut p, *k, *t, d),
            Edit::Convert(k) => edit::convert_point(&mut p, *k, Some(Point::new(end[0], end[1]))),
            Edit::Pull(k, h, anchor) => edit::move_handle(&mut p, *k, *h, Point::new(anchor.x + d[0], anchor.y + d[1]), true),
        }
        .ok()?;
        Some(p)
    }
}

/// Is Direct Selection what the pointer does now: its own tool, or a Pen (the Pen, Freeform Pen
/// or Curvature Pen), an anchor point tool or Convert Point with ⌘/Ctrl held.
pub(crate) fn direct(tool: Tool, mods: Modifiers) -> bool {
    tool == Tool::DirectSelection
        || (matches!(tool, Tool::Pen | Tool::FreeformPen | Tool::CurvaturePen | Tool::AddAnchorPoint | Tool::DeleteAnchorPoint | Tool::ConvertPoint)
            && mods.command)
}

/// Is Convert Point what the pointer does now: its own tool, or the Pen with ⌥ held, also while a
/// path is being drawn (a press that hits no anchor still places a point). ⌘/Ctrl wins over both
/// (Direct Selection).
pub(crate) fn converting(tool: Tool, mods: Modifiers) -> bool {
    !mods.command && (tool == Tool::ConvertPoint || (tool == Tool::Pen && mods.alt))
}

/// The tools that take every pointer event on the canvas, not just a press that hits a path.
fn owns(tool: Tool) -> bool {
    matches!(tool, Tool::DirectSelection | Tool::ConvertPoint)
}

/// `path` without the anchors at `gone` (`[subpath, knot]`), as Reference's Delete with Direct
/// Selection removes them: each anchor goes with the segments that touch it, so the path opens
/// there rather than joining the neighbours (the Delete Anchor Point tool's edit). What's left of
/// a subpath is its runs of consecutive kept anchors, each an open subpath; a closed subpath's
/// run wraps around its start. A subpath with nothing deleted is unchanged.
pub(crate) fn without_anchors(path: &Path, gone: &[[usize; 2]]) -> Path {
    let mut subpaths = Vec::new();
    for (s, sp) in path.subpaths.iter().enumerate() {
        let n = sp.knots.len();
        let keep: Vec<bool> = (0..n).map(|k| !gone.contains(&[s, k])).collect();
        if keep.iter().all(|&k| k) {
            subpaths.push(sp.clone());
            continue;
        }
        // Walk from just after a deleted anchor, so a closed subpath's wrapping run stays whole.
        let start = if sp.closed { keep.iter().position(|&k| !k).map_or(0, |d| d + 1) } else { 0 };
        let mut run = Vec::new();
        for i in 0..n {
            let k = if sp.closed { (start + i) % n } else { i };
            match (keep.get(k), sp.knots.get(k)) {
                (Some(true), Some(knot)) => run.push(*knot),
                _ if !run.is_empty() => subpaths.push(photosplice_doc::vector::Subpath { closed: false, knots: std::mem::take(&mut run), op: sp.op }),
                _ => {}
            }
        }
        if !run.is_empty() {
            subpaths.push(photosplice_doc::vector::Subpath { closed: false, knots: run, op: sp.op });
        }
    }
    Path { subpaths, ..path.clone() }
}

/// What ⌫ / Delete would leave with Direct Selection: the selected anchors' path and what's left
/// of it; `None` when no anchor of a shown path is selected.
pub(crate) fn anchor_deletion(app: &PhotospliceApp) -> Option<(PathRef, Path)> {
    let ds = &app.ui.direct_selection;
    if app.ui.tool != Tool::DirectSelection || ds.anchors.is_empty() {
        return None;
    }
    let (target, path) = candidates(app).into_iter().find(|(r, _)| ds.target.as_ref() == Some(r))?;
    let left = without_anchors(&path, &ds.anchors);
    (left != path).then_some((target, left))
}

/// ⌫ / Delete with Direct Selection and anchors selected: they go ([`without_anchors`]) in one
/// step, and the work path goes when none are left. `None` when there's nothing to delete, so
/// the key does what it otherwise does. It used to reach Edit › Clear, which with no pixel
/// selection deletes the layer: deleting one anchor of a shape deleted the whole shape layer.
pub(crate) fn delete_selected_anchors(app: &mut PhotospliceApp) -> Option<Result<(), String>> {
    let (target, left) = anchor_deletion(app)?;
    let r = if left.is_empty() && target == PathRef::Work {
        app.run("path.delete", json!({"name": "work"}))
    } else {
        let mut p = target.params();
        p["path"] = photosplice_engine::vector_cmds::path_json(&left);
        p["action"] = json!("delete");
        app.run("path.pen", p)
    };
    app.ui.direct_selection.anchors.clear();
    app.ui.direct_selection.segment = None;
    Some(r.map(|_| ()))
}

/// Does the canvas draw Direct Selection's overlay instead of the plain path outlines? The Add /
/// Delete Anchor Point tools show it too: they edit the same paths. So does the Pen with ⌥ held
/// (Convert Point), so the anchors it converts can be seen.
pub fn shows(app: &PhotospliceApp, mods: Modifiers) -> bool {
    let anchors = matches!(app.ui.tool, Tool::ConvertPoint | Tool::AddAnchorPoint | Tool::DeleteAnchorPoint);
    direct(app.ui.tool, mods) || converting(app.ui.tool, mods) || anchors || app.ui.direct_selection.drag.is_some()
}

/// The paths Direct Selection edits, front first: the targeted vector mask or the active shape
/// layer's path, then the work path or saved path the Paths panel selects.
pub(crate) fn candidates(app: &PhotospliceApp) -> Vec<(PathRef, Path)> {
    let layer = crate::vector_ui::targeted_vector_mask(app).or_else(|| crate::vector_ui::active_shape_path(app));
    let doc_path = crate::vector_ui::shown_doc_path(app);
    layer.map(|(id, p)| (PathRef::Layer(id), p)).into_iter().chain(doc_path).collect()
}

/// The active paths, front first (the same as [`candidates`]).
pub fn active_paths(app: &PhotospliceApp) -> Vec<(PathRef, Path)> {
    candidates(app)
}

fn retracted(k: &photosplice_doc::Knot, h: Handle) -> bool {
    let c = if h == Handle::In { k.in_ctrl } else { k.out_ctrl };
    (c.x - k.anchor.x).abs() < 1e-9 && (c.y - k.anchor.y).abs() < 1e-9
}

/// The handles shown on `path`: both of every selected anchor and the two of a clicked segment
/// (retracted handles sit on their anchor and don't show).
fn shown_handles(ds: &DirectSelection, path: &Path) -> Vec<([usize; 2], Handle)> {
    let knot = |r: [usize; 2]| path.subpaths.get(r[0]).and_then(|s| s.knots.get(r[1]));
    let mut out: Vec<([usize; 2], Handle)> = ds.anchors.iter().flat_map(|&r| [(r, Handle::In), (r, Handle::Out)]).collect();
    if let Some([s, k]) = ds.segment
        && let Some(sp) = path.subpaths.get(s)
    {
        let n = sp.knots.len();
        let next = k.checked_add(1).filter(|&j| j < n).or((sp.closed && n > 1).then_some(0));
        out.push(([s, k], Handle::Out));
        out.extend(next.map(|j| ([s, j], Handle::In)));
    }
    out.retain(|&(r, h)| knot(r).is_some_and(|k| !retracted(k, h)));
    out
}

/// Canvas pointer events for Direct Selection and the Pen's ⌘ / ⌥ modes; false when the event is
/// not theirs.
pub fn pointer(app: &mut PhotospliceApp, ev: ToolEvent, mods: Modifiers) -> bool {
    let tool = app.ui.tool;
    match ev {
        ToolEvent::Down { x, y, .. } => {
            let pen_idle = !app.ui.pen.drawing();
            let convert = converting(tool, mods);
            if !(direct(tool, mods) || convert) {
                return false;
            }
            if !convert && tool != Tool::DirectSelection && !pen_idle {
                // ⌘-click ends the path being drawn, which becomes editable, as in Photoshop.
                // ⌥ edits it while it is being drawn.
                crate::pen_tool::end(app);
            }
            press(app, [x, y], mods, convert)
        }
        ToolEvent::Move { x, y, .. } => {
            let ds = &mut app.ui.direct_selection;
            match &mut ds.drag {
                Some(Drag::Edit { base, edit, start, end, preview, .. }) => {
                    *end = edit.constrain(*start, [x, y], mods.shift);
                    *preview = edit.preview(base, *start, *end);
                }
                Some(Drag::Marquee { end, .. }) => *end = [x, y],
                None => return owns(tool),
            }
            true
        }
        ToolEvent::Up { x, y } => match app.ui.direct_selection.drag.take() {
            Some(Drag::Edit { target, edit, start, .. }) => {
                let end = edit.constrain(start, [x, y], mods.shift);
                release(app, target, &edit, start, end);
                true
            }
            Some(Drag::Marquee { start, add, .. }) => {
                marquee(app, start, [x, y], add);
                true
            }
            None => owns(tool),
        },
    }
}

/// A press: pick what's under the pointer and start a drag. False lets the Pen handle a ⌥-press
/// that hit nothing; the Convert Point tool has nothing else to do, so it keeps the press.
fn press(app: &mut PhotospliceApp, p: [f64; 2], mods: Modifiers, convert: bool) -> bool {
    let own_tool = app.ui.tool == Tool::ConvertPoint;
    let tol = 6.0 / f64::from(app.point_zoom().max(0.01));
    let ds = &app.ui.direct_selection;
    let found = candidates(app).into_iter().find_map(|(r, path)| {
        let handles = if ds.target.as_ref() == Some(&r) { shown_handles(ds, &path) } else { Vec::new() };
        edit::hit(&path, Point::new(p[0], p[1]), tol, &handles).map(|h| (r, path, h))
    });
    // Pen + ⌥ on the point just placed: its outgoing handle alone.
    let pull = found.as_ref().filter(|_| convert && !own_tool).and_then(|(r, path, hit)| {
        let (end, h) = crate::pen_tool::drawing_end(app, r.clone(), path)?;
        let kn = path.subpaths.get(end[0]).and_then(|s| s.knots.get(end[1]))?;
        matches!(hit, Hit::Anchor(k) if *k == end).then_some(Edit::Pull(end, h, kn.anchor))
    });
    let ds = &mut app.ui.direct_selection;
    let Some((target, base, hit)) = found else {
        if convert {
            return own_tool;
        }
        ds.drag = Some(Drag::Marquee { start: p, end: p, add: mods.shift });
        return true;
    };
    if ds.target.as_ref() != Some(&target) {
        *ds = DirectSelection { target: Some(target.clone()), ..Default::default() };
    }
    let edit = if let Some(pull) = pull {
        pull
    } else {
        match hit {
            Hit::Handle(k, h) => {
                let kn = base.subpaths.get(k[0]).and_then(|s| s.knots.get(k[1]));
                let from = kn.map_or(Point::new(p[0], p[1]), |kn| if h == Handle::In { kn.in_ctrl } else { kn.out_ctrl });
                // Convert Point (or ⌥) moves a handle alone: the point becomes a corner.
                Edit::Handle(k, h, from, mods.alt || convert)
            }
            Hit::Anchor(k) if convert => {
                if own_tool {
                    // The tool selects the anchor it works on, so the anchor's handles show.
                    ds.segment = None;
                    ds.anchors = vec![k];
                }
                Edit::Convert(k)
            }
            // Pen + ⌥ on a segment does nothing.
            Hit::Segment(..) if convert => return true,
            Hit::Anchor(k) => {
                ds.segment = None;
                if mods.alt {
                    ds.anchors = edit::subpath_anchors(&base, k[0]);
                } else if mods.shift {
                    // ⇧-click toggles the anchor; a click that deselects drags nothing.
                    if let Some(i) = ds.anchors.iter().position(|a| *a == k) {
                        ds.anchors.remove(i);
                        return true;
                    }
                    ds.anchors.push(k);
                } else if !ds.anchors.contains(&k) {
                    ds.anchors = vec![k];
                }
                Edit::Anchors(ds.anchors.clone())
            }
            Hit::Segment(k, _) if mods.alt => {
                ds.segment = None;
                ds.anchors = edit::subpath_anchors(&base, k[0]);
                Edit::Anchors(ds.anchors.clone())
            }
            Hit::Segment(k, t) => {
                ds.anchors.clear();
                ds.segment = Some(k);
                Edit::Segment(k, t)
            }
        }
    };
    ds.drag = Some(Drag::Edit { target, base, edit, start: p, end: p, preview: None });
    true
}

/// End of an edit drag: commit it as one command. A click (no movement) commits nothing, except
/// Pen + ⌥ on an anchor, which makes it a corner.
fn release(app: &mut PhotospliceApp, target: PathRef, edit: &Edit, start: [f64; 2], end: [f64; 2]) {
    let moved = (end[0] - start[0]).hypot(end[1] - start[1]) * f64::from(app.point_zoom()) >= 1.0;
    let (id, mut params) = match edit {
        Edit::Convert([s, k]) if !moved => ("path.convertPoint", json!({"subpath": s, "knot": k})),
        // A click: the handle goes back onto its anchor.
        Edit::Pull(k, h, anchor) if !moved => Edit::Handle(*k, *h, *anchor, true).command(start, start),
        _ if !moved => return,
        e => e.command(start, end),
    };
    if let (Some(p), Some(t)) = (params.as_object_mut(), target.params().as_object()) {
        p.extend(t.clone());
    }
    if let Err(e) = app.run(id, params) {
        app.ui.status = e;
        app.ui.status_error = true;
    }
}

/// End of a marquee: select the anchors inside it on the frontmost path that has any (⇧ adds).
/// A click on empty canvas deselects.
fn marquee(app: &mut PhotospliceApp, start: [f64; 2], end: [f64; 2], add: bool) {
    let rect = [start[0], start[1], end[0], end[1]];
    let hits = candidates(app).into_iter().map(|(r, path)| (r, edit::anchors_in(&path, rect))).find(|(_, a)| !a.is_empty());
    let ds = &mut app.ui.direct_selection;
    match hits {
        Some((r, anchors)) if add && ds.target.as_ref() == Some(&r) => {
            for a in anchors {
                if !ds.anchors.contains(&a) {
                    ds.anchors.push(a);
                }
            }
            ds.segment = None;
        }
        Some((r, anchors)) => *ds = DirectSelection { target: Some(r), anchors, ..Default::default() },
        None if add => {}
        None => {
            ds.anchors.clear();
            ds.segment = None;
        }
    }
}

/// Arrow keys with Direct Selection and selected anchors (#4486), as in the reference: nudge them
/// 1 px (⇧ 10 px) through `path.moveAnchors`, one history step per press. Not while a drag is
/// in progress. Returns true when a key was used.
pub fn arrow_keys(app: &mut PhotospliceApp, ctx: &egui::Context) -> bool {
    let ds = &app.ui.direct_selection;
    let Some(target) = ds.target.clone().filter(|_| app.ui.tool == Tool::DirectSelection && !ds.anchors.is_empty() && ds.drag.is_none()) else {
        return false;
    };
    let anchors = ds.anchors.clone();
    use egui::Key;
    let keys = [(Key::ArrowLeft, -1.0, 0.0), (Key::ArrowRight, 1.0, 0.0), (Key::ArrowUp, 0.0, -1.0), (Key::ArrowDown, 0.0, 1.0)];
    for (key, ux, uy) in keys {
        // ⇧ first: `consume_key` ignores an extra ⇧.
        for mods in [Modifiers::SHIFT, Modifiers::NONE] {
            if ctx.input_mut(|i| i.consume_key(mods, key)) {
                let k = if mods.shift { 10.0 } else { 1.0 };
                let mut params = json!({"anchors": anchors, "move": [ux * k, uy * k]});
                if let (Some(p), Some(t)) = (params.as_object_mut(), target.params().as_object()) {
                    p.extend(t.clone());
                }
                if let Err(e) = app.run("path.moveAnchors", params) {
                    app.ui.status = e;
                    app.ui.status_error = true;
                }
                return true;
            }
        }
    }
    false
}

/// Paths with their anchors (selected ones filled), the shown handles, the drag's preview in
/// place of its path, and the marquee. `paths` false (View › Show › Target Path off) leaves only
/// the marquee.
pub fn draw_overlay(app: &PhotospliceApp, painter: &egui::Painter, to_scr: &dyn Fn([f64; 2]) -> Pos2, accent: Color32, paths: bool) {
    let ds = &app.ui.direct_selection;
    let shown = if paths { candidates(app) } else { Vec::new() };
    for (r, path) in shown {
        let path = match &ds.drag {
            Some(Drag::Edit { target, preview: Some(p), .. }) if *target == r => p.clone(),
            _ => path,
        };
        crate::vector_ui::draw_outline(painter, &path, to_scr, accent);
        let ours = ds.target == Some(r);
        for &(k, h) in if ours { shown_handles(ds, &path) } else { Vec::new() }.iter() {
            if let Some(kn) = path.subpaths.get(k[0]).and_then(|s| s.knots.get(k[1])) {
                let c = if h == Handle::In { kn.in_ctrl } else { kn.out_ctrl };
                crate::vector_ui::draw_handle(painter, to_scr([kn.anchor.x, kn.anchor.y]), to_scr([c.x, c.y]), accent);
            }
        }
        for (s, sp) in path.subpaths.iter().enumerate() {
            for (k, kn) in sp.knots.iter().enumerate() {
                crate::vector_ui::draw_anchor(painter, to_scr([kn.anchor.x, kn.anchor.y]), ours && ds.anchors.contains(&[s, k]), accent);
            }
        }
    }
    if let Some(Drag::Marquee { start, end, .. }) = &ds.drag {
        let pts = [*start, [end[0], start[1]], *end, [start[0], end[1]]].map(to_scr);
        crate::tool_feedback::draw_ants(painter, &pts, true);
    }
}

#[cfg(test)]
#[path = "direct_select_tests.rs"]
mod tests;
