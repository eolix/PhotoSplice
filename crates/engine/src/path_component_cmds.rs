//! Path components, what Reference's Path Selection tool (A) selects: a component is a run of
//! subpaths filled together (`Path::components`, a new one wherever a subpath isn't a `Join`),
//! folded into the path with its first subpath's operation. These commands move, align,
//! distribute, arrange and set the operation of the components the options bar's Path
//! Operations, Path Alignment and Path Arrangement menus act on.
//!
//! Every command targets a path like `path.transform`: `"name":"work"` (default), a saved path's
//! name, or `"layer"` with `"layer":id?` for a shape layer's path or a layer's vector mask.
//! Components are addressed by index in `Path::components` order (`path.components.info` lists
//! them); `components` absent means all of them.

use photosplice_doc::vector::{Path, PathOp, Subpath};
use photosplice_doc::{LayerContent, LayerId};
use photosplice_geom::Affine;
use serde_json::{Value, json};

use crate::commands::CommandSpec;
use crate::path_edit_cmds::edit_path;
use crate::vector_cmds::{bad, has_doc, layer_id, path_json, transform_target, with_shape};
use crate::{EngineError, Result, Session};

/// Offsets beyond this are mistakes (the same bound as `path.transform`).
const MAX: f64 = 1_000_000.0;

/// The targeted path's name and layer, and a copy of the path.
fn target(s: &Session, p: &Value) -> Result<(String, Option<LayerId>, Path)> {
    let name = p.get("name").and_then(Value::as_str).unwrap_or("work").to_owned();
    let layer = if name == "layer" { Some(layer_id(s, p)?) } else { None };
    let path = transform_target(s, &name, layer)?;
    Ok((name, layer, path))
}

/// The selected component indices (sorted, unique), all of them when `components` is absent.
fn selected(cmd: &str, p: &Value, path: &Path) -> Result<Vec<usize>> {
    let n = path.components().len();
    let Some(v) = p.get("components") else { return Ok((0..n).collect()) };
    let list = v.as_array().ok_or_else(|| bad(cmd, "`components` must list component indices"))?;
    let mut out = Vec::with_capacity(list.len());
    for i in list {
        let i = i
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < n)
            .ok_or_else(|| bad(cmd, format!("component indices run from 0 to {}", n.saturating_sub(1))))?;
        out.push(i);
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err(bad(cmd, "no path components selected"));
    }
    Ok(out)
}

/// The tight bounds of component `c` (its curve extremes, not its handles).
fn bounds(path: &Path, c: &std::ops::Range<usize>) -> Option<(f64, f64, f64, f64)> {
    let part = Path { subpaths: path.subpaths.get(c.clone())?.to_vec(), fill_rule: path.fill_rule, inverted: false };
    photosplice_vector::align::tight_bounds(&part)
}

/// Moves each listed component by its own offset (`(component, dx, dy)`).
fn shift(path: &mut Path, moves: &[(usize, f64, f64)]) {
    let comps = path.components();
    for (c, dx, dy) in moves {
        let Some(r) = comps.get(*c) else { continue };
        if dx.abs() < 1e-12 && dy.abs() < 1e-12 {
            continue;
        }
        let a = Affine::translate(*dx, *dy);
        for sp in path.subpaths.get_mut(r.clone()).into_iter().flatten() {
            for k in &mut sp.knots {
                *k = k.transform(&a);
            }
        }
    }
}

fn info(s: &mut Session, p: &Value) -> Result<Value> {
    let (name, _, path) = target(s, p)?;
    let list: Vec<Value> = path
        .components()
        .iter()
        .enumerate()
        .map(|(i, c)| {
            json!({
                "index": i,
                "subpaths": [c.start, c.end],
                "op": op_name(path.effective_op(c.start)),
                "bounds": bounds(&path, c).map(|(x0, y0, x1, y1)| [x0, y0, x1 - x0, y1 - y0]),
            })
        })
        .collect();
    Ok(json!({ "name": name, "components": list }))
}

fn move_components(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "path.components.move";
    let (_, layer, path) = target(s, p)?;
    let sel = selected(CMD, p, &path)?;
    let d = crate::vector_cmds::nums::<2>(p, "move")
        .filter(|d| d.iter().all(|v| v.is_finite() && v.abs() <= MAX))
        .ok_or_else(|| bad(CMD, "`move` must be [dx, dy] with finite numbers of magnitude at most 1000000"))?;
    // A whole live shape moved stays live, as a moved rectangle keeps its corner radii.
    let whole = sel.len() == path.components().len();
    if whole && let Some(id) = layer.filter(|id| is_shape(s, *id)) {
        let r = with_shape(s, id, "Drag Path", |sh, _| {
            crate::vector_cmds::transform_shape(sh, &Affine::translate(d[0], d[1]));
            sh.psd_raw = None;
            Ok(path_json(&sh.path))
        })?;
        return Ok(json!({ "name": "layer", "path": r, "components": sel }));
    }
    let moves: Vec<(usize, f64, f64)> = sel.iter().map(|c| (*c, d[0], d[1])).collect();
    let mut r = edit_path(s, CMD, p, "Drag Path", |path| {
        shift(path, &moves);
        Ok(())
    })?;
    insert(&mut r, "components", json!(sel));
    Ok(r)
}

/// How `path.components.align` lines components up.
#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    HCenter,
    Right,
    Top,
    VCenter,
    Bottom,
    /// Equal gaps from left to right.
    Widths,
    /// Equal gaps from top to bottom.
    Heights,
}

impl Align {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "left" => Self::Left,
            "hcenter" | "horizontalCenters" => Self::HCenter,
            "right" => Self::Right,
            "top" => Self::Top,
            "vcenter" | "verticalCenters" => Self::VCenter,
            "bottom" => Self::Bottom,
            "widths" | "distributeWidths" => Self::Widths,
            "heights" | "distributeHeights" => Self::Heights,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Left => "Align Left Edges",
            Self::HCenter => "Align Horizontal Centers",
            Self::Right => "Align Right Edges",
            Self::Top => "Align Top Edges",
            Self::VCenter => "Align Vertical Centers",
            Self::Bottom => "Align Bottom Edges",
            Self::Widths => "Distribute Widths",
            Self::Heights => "Distribute Heights",
        }
    }
}

fn align(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "path.components.align";
    let how = p
        .get("align")
        .and_then(Value::as_str)
        .and_then(Align::parse)
        .ok_or_else(|| bad(CMD, "`align` must be left|hcenter|right|top|vcenter|bottom|widths|heights"))?;
    let to_canvas = match p.get("to").and_then(Value::as_str) {
        None | Some("selection") => false,
        Some("canvas") => true,
        Some(o) => return Err(bad(CMD, format!("`to` must be selection or canvas, not {o}"))),
    };
    let (_, _, path) = target(s, p)?;
    let sel = selected(CMD, p, &path)?;
    let comps = path.components();
    let boxes: Vec<(usize, (f64, f64, f64, f64))> = sel.iter().filter_map(|c| Some((*c, bounds(&path, comps.get(*c)?)?))).collect();
    let distribute = matches!(how, Align::Widths | Align::Heights);
    // Lining components up with each other needs two (spacing them out, three); the canvas is a
    // reference of its own.
    let need = match (distribute, to_canvas) {
        (false, true) => 1,
        (false, false) | (true, true) => 2,
        (true, false) => 3,
    };
    if boxes.len() < need {
        return Err(bad(CMD, format!("select at least {need} path components with points to {}", if distribute { "distribute" } else { "align" })));
    }
    let reference = if to_canvas {
        let d = s.active().ok_or(EngineError::NoDocument)?;
        (0.0, 0.0, f64::from(d.doc.size.width), f64::from(d.doc.size.height))
    } else {
        boxes
            .iter()
            .map(|(_, b)| *b)
            .fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
    };
    let (rx0, ry0, rx1, ry1) = reference;
    let moves: Vec<(usize, f64, f64)> = if distribute {
        // Sorted by their left (top) edges, spread so the gaps between them are equal across the
        // reference.
        let horizontal = how == Align::Widths;
        let mut order = boxes.clone();
        order.sort_by(|a, b| if horizontal { a.1.0.total_cmp(&b.1.0) } else { a.1.1.total_cmp(&b.1.1) });
        let size = |b: &(f64, f64, f64, f64)| if horizontal { b.2 - b.0 } else { b.3 - b.1 };
        let span = if horizontal { rx1 - rx0 } else { ry1 - ry0 };
        let gap = (span - order.iter().map(|(_, b)| size(b)).sum::<f64>()) / (order.len() - 1) as f64;
        let mut at = if horizontal { rx0 } else { ry0 };
        order
            .iter()
            .map(|(c, b)| {
                let m = if horizontal { (*c, at - b.0, 0.0) } else { (*c, 0.0, at - b.1) };
                at += size(b) + gap;
                m
            })
            .collect()
    } else {
        boxes
            .iter()
            .map(|(c, b)| match how {
                Align::Left => (*c, rx0 - b.0, 0.0),
                Align::HCenter => (*c, (rx0 + rx1 - b.0 - b.2) / 2.0, 0.0),
                Align::Right => (*c, rx1 - b.2, 0.0),
                Align::Top => (*c, 0.0, ry0 - b.1),
                Align::VCenter => (*c, 0.0, (ry0 + ry1 - b.1 - b.3) / 2.0),
                _ => (*c, 0.0, ry1 - b.3),
            })
            .collect()
    };
    let mut r = edit_path(s, CMD, p, how.label(), |path| {
        shift(path, &moves);
        Ok(())
    })?;
    insert(&mut r, "components", json!(sel));
    Ok(r)
}

/// The component order after `order` acts on the selected ones (`sel`, sorted) of `n`.
fn arranged(n: usize, sel: &[usize], order: &str) -> Option<Vec<usize>> {
    let picked = |i: &usize| sel.binary_search(i).is_ok();
    let mut v: Vec<usize> = (0..n).collect();
    match order {
        "front" => {
            let (s, mut rest): (Vec<usize>, Vec<usize>) = v.into_iter().partition(picked);
            rest.extend(s);
            v = rest;
        }
        "back" => {
            let (mut s, rest): (Vec<usize>, Vec<usize>) = v.into_iter().partition(picked);
            s.extend(rest);
            v = s;
        }
        "forward" => {
            // From the top down, each selected one steps over the unselected one above it.
            for i in (0..n.saturating_sub(1)).rev() {
                if v.get(i).is_some_and(picked) && v.get(i + 1).is_some_and(|j| !picked(j)) {
                    v.swap(i, i + 1);
                }
            }
        }
        "backward" => {
            for i in 1..n {
                if v.get(i).is_some_and(picked) && v.get(i - 1).is_some_and(|j| !picked(j)) {
                    v.swap(i, i - 1);
                }
            }
        }
        _ => return None,
    }
    Some(v)
}

fn arrange(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "path.components.arrange";
    let order = p.get("order").and_then(Value::as_str).unwrap_or_default().to_string();
    let label = match order.as_str() {
        "front" => "Bring Shape To Front",
        "forward" => "Bring Shape Forward",
        "backward" => "Send Shape Backward",
        "back" => "Send Shape To Back",
        _ => return Err(bad(CMD, "`order` must be front|forward|backward|back")),
    };
    let (_, _, path) = target(s, p)?;
    let sel = selected(CMD, p, &path)?;
    let n = path.components().len();
    let new_order = arranged(n, &sel, &order).ok_or_else(|| bad(CMD, "unknown order"))?;
    // Where the selected components end up, for the caller's selection.
    let now: Vec<usize> = new_order.iter().enumerate().filter(|(_, c)| sel.binary_search(c).is_ok()).map(|(i, _)| i).collect();
    let mut r = edit_path(s, CMD, p, label, |path| {
        let comps = path.components();
        let mut subpaths: Vec<Subpath> = Vec::with_capacity(path.subpaths.len());
        for c in &new_order {
            let r = comps.get(*c).ok_or("component vanished")?;
            subpaths.extend(path.subpaths.get(r.clone()).ok_or("component vanished")?.iter().cloned());
        }
        path.subpaths = subpaths;
        Ok(())
    })?;
    insert(&mut r, "components", json!(now));
    Ok(r)
}

fn set_op(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "path.components.setOp";
    let (op, label) = match p.get("op").and_then(Value::as_str) {
        Some("combine") => (PathOp::Combine, "Combine Shapes"),
        Some("subtract") => (PathOp::Subtract, "Subtract Front Shape"),
        Some("intersect") => (PathOp::Intersect, "Intersect Shape Areas"),
        Some("exclude") => (PathOp::Exclude, "Exclude Overlapping Shapes"),
        _ => return Err(bad(CMD, "`op` must be combine|subtract|intersect|exclude")),
    };
    let (_, _, path) = target(s, p)?;
    let sel = selected(CMD, p, &path)?;
    let mut r = edit_path(s, CMD, p, label, |path| {
        let comps = path.components();
        for c in &sel {
            if let Some(sp) = comps.get(*c).and_then(|r| path.subpaths.get_mut(r.start)) {
                sp.op = op;
            }
        }
        Ok(())
    })?;
    insert(&mut r, "components", json!(sel));
    Ok(r)
}

fn op_name(op: PathOp) -> &'static str {
    match op {
        PathOp::Combine => "combine",
        PathOp::Subtract => "subtract",
        PathOp::Intersect => "intersect",
        PathOp::Exclude => "exclude",
        PathOp::Join => "join",
    }
}

fn is_shape(s: &Session, id: LayerId) -> bool {
    s.active().and_then(|d| d.doc.layer(id)).is_some_and(|l| matches!(l.content, LayerContent::Shape(_)))
}

fn insert(r: &mut Value, key: &str, v: Value) {
    if let Some(o) = r.as_object_mut() {
        o.insert(key.into(), v);
    }
}

pub fn specs() -> Vec<CommandSpec> {
    const TARGET: &str = r#""name":str|"work"|"layer"="work","layer":id? (with "layer": a shape layer's path or a vector mask),"components":[index,…]? (Path::components order; default all)"#;
    let spec = |id: &'static str, label: &'static str, params: &str, result: &str, run: fn(&mut Session, &Value) -> Result<Value>| CommandSpec {
        id,
        label,
        menu: &[],
        shortcut: None,
        params: crate::vector_cmds::leak(format!("{{{TARGET}{params}}} → {result}")),
        enabled: has_doc,
        run,
        journal: true,
    };
    vec![
        spec("path.components.info", "Path Components", "", "{name,components:[{index,subpaths:[start,end],op,bounds:[x,y,w,h]|null}]}", info),
        spec("path.components.move", "Drag Path", r#","move":[dx,dy]"#, "{name,path,components}", move_components),
        spec(
            "path.components.align",
            "Align Path Components",
            r#","align":"left|hcenter|right|top|vcenter|bottom|widths|heights" (widths/heights: equal gaps between them),"to":"selection|canvas"="selection" (to each other: 2+ components, 3+ to distribute)"#,
            "{name,path,components}",
            align,
        ),
        spec(
            "path.components.arrange",
            "Arrange Path Components",
            r#","order":"front|forward|backward|back""#,
            "{name,path,components (their new indices)}",
            arrange,
        ),
        spec("path.components.setOp", "Path Operation", r#","op":"combine|subtract|intersect|exclude""#, "{name,path,components}", set_op),
    ]
}

#[cfg(test)]
#[path = "path_component_cmds/tests.rs"]
mod tests;
