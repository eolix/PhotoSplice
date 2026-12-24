//! Replace Contents keeps the smart object's placed transform, as Reference does: the new file is
//! placed at the same scale, rotation and skew as the contents it replaces, centred where their
//! centre stood, and its warp follows it onto the new contents' box (#11529).
//!
//! Measured in Reference (a 1000 px canvas at 72 ppi, PNG files): a 100 px file placed at 50 %
//! (a 50 px frame) replaced by a 400 px file shows 200 px, by a 200 × 50 file 100 × 25, both
//! centred on the old centre; a 30° rotation is kept; an Arc warp is re-based on the new
//! contents (it scales with them). An axis-aligned result is moved onto whole pixels (the box's
//! top-left rounded, 487.5 → 488), a rotated or projective one is not.

use photosplice_geom::Affine;
use photosplice_geom::warp::{Warp, WarpStyle};

use super::{Document, LayerId, Result, SmartObject, affine_homography, placement, set_placement, smart, smart_mut, snap_affine, source_box};

/// The contents' box in source pixels: what the placement maps into the document. A PDF placed
/// from a PSD is drawn in the pixel space of the size its placed layer stored, so that is its box;
/// contents that can't be decoded keep the box their placed layer recorded.
pub(super) fn contents_frame(doc: &Document, sm: &SmartObject) -> Option<[f64; 4]> {
    let vector = super::source_bytes(&doc.metadata, &sm.source).is_some_and(|(_, bytes)| super::is_vector_source(&bytes));
    if vector && let Some(frame) = placed_frame(sm) {
        return Some(frame);
    }
    source_box(doc, sm).or_else(|| placed_frame(sm))
}

/// The source-pixel box a PSD placed layer records for its embedded file.
fn placed_frame(sm: &SmartObject) -> Option<[f64; 4]> {
    let d = photosplice_io::smart_map::sold_descriptor(sm.psd_raw.as_deref()?)?;
    let (w, h) = photosplice_io::smart_map::stored_size(&d)?;
    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some([0.0, 0.0, w, h])
}

fn valid_box(b: [f64; 4]) -> bool {
    b.iter().all(|v| v.is_finite()) && b[2] > b[0] && b[3] > b[1]
}

/// The map from the old box onto the new one, per axis: what carries a warp, whose knots and
/// bend are shares of its box, onto the new contents.
fn box_map(old: [f64; 4], new: [f64; 4]) -> Option<Affine> {
    let (kx, ky) = ((new[2] - new[0]) / (old[2] - old[0]), (new[3] - new[1]) / (old[3] - old[1]));
    if !(kx.is_finite() && ky.is_finite() && kx > 0.0 && ky > 0.0) {
        return None;
    }
    Some(Affine { m: [kx, 0.0, 0.0, ky, new[0] - kx * old[0], new[1] - ky * old[1]] })
}

/// The warp of the replaced contents carried onto the new contents' box `new` through `map` (the
/// old box onto the new): a preset keeps its style and bend over the new box, as Reference's Arc
/// does; a custom mesh keeps its shape relative to the box; a cylinder moves its silhouettes and
/// edges with the box and keeps its depth in proportion, so a PSD save still writes it as one.
fn rebase_warp(w: &Warp, map: &Affine, new: [f64; 4]) -> Option<Warp> {
    let [kx, _, _, ky, ex, ey] = map.m;
    match w.style {
        WarpStyle::None => Some(Warp::none(new)),
        WarpStyle::Custom => match w.mesh.as_ref() {
            Some(m) => Some(Warp::custom(m.map_points(|p| [kx * p[0] + ex, ky * p[1] + ey]), new)),
            None => Some(Warp { bounds: new, ..w.clone() }),
        },
        WarpStyle::Cylinder => {
            let v: [f64; 7] = w.values.as_slice().try_into().ok()?;
            let x = |u: f64| kx * u + ex;
            let y = |u: f64| ky * u + ey;
            Warp::cylinder(&[x(v[0]), y(v[1]), x(v[2]), y(v[3]), v[4] * ky / kx, v[5] * ky / kx, v[6]], new)
        }
        _ => Some(Warp { bounds: new, mesh: None, ..w.clone() }),
    }
}

/// Places smart object `id`'s new contents with the transform of the contents they replace
/// (`old`, their box measured before the swap): the new box's centre lands on the old box's
/// centre, and an axis-aligned placement is snapped so the box starts on a whole pixel. Returns
/// a note when a box can't be measured (the placement is then kept as it was) or the warp could
/// not follow; a replacement of the same box changes nothing and says nothing.
pub(super) fn keep_placed_transform(doc: &mut Document, id: LayerId, old: Option<[f64; 4]>) -> Result<Vec<String>> {
    let name = doc.layer(id).map(|l| l.name.clone()).unwrap_or_default();
    let new = contents_frame(doc, smart(doc, id)?);
    let (Some(old), Some(new)) = (old.filter(|b| valid_box(*b)), new.filter(|b| valid_box(*b))) else {
        return Ok(vec![format!("layer \"{name}\": the box of the replaced contents could not be measured, so the new contents keep its transform from their top-left corner")]);
    };
    let shift = Affine::translate((old[0] + old[2] - new[0] - new[2]) / 2.0, (old[1] + old[3] - new[1] - new[3]) / 2.0);
    let sm = smart_mut(doc, id)?;
    let mut notes = Vec::new();
    if let Some(w) = sm.warp.as_ref() {
        match box_map(old, new).and_then(|m| rebase_warp(w, &m, new)) {
            Some(w) => sm.warp = Some(w),
            None => notes.push(format!("layer \"{name}\": its warp could not follow the new contents, so it was kept as it was: check Edit ▸ Transform ▸ Warp")),
        }
    }
    match sm.perspective {
        None => {
            let mut t = sm.transform.mul(&shift);
            let [a, b, c, d, e, f] = t.m;
            if b.abs() < 1e-12 && c.abs() < 1e-12 {
                // The box's top-left on the canvas (a flip puts it at the other corner).
                let x0 = (a * new[0]).min(a * new[2]) + e;
                let y0 = (d * new[1]).min(d * new[3]) + f;
                let snap = |v: f64| if v.is_finite() { (v + 0.5).floor() - v } else { 0.0 };
                t.m[4] += snap(x0);
                t.m[5] += snap(y0);
            }
            sm.transform = snap_affine(t);
        }
        Some(_) => {
            let h = placement(sm).mul(&affine_homography(&shift));
            set_placement(sm, h);
        }
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_map_and_cylinder_rebase_follow_the_box() {
        let m = box_map([0.0, 0.0, 100.0, 100.0], [0.0, 0.0, 400.0, 200.0]).unwrap();
        assert_eq!(m.m, [4.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        assert!(box_map([0.0, 0.0, 0.0, 10.0], [0.0, 0.0, 4.0, 4.0]).is_none());
        let cyl = Warp::cylinder(&[10.0, 50.0, 60.0, 10.0, 0.3, 0.3, 0.5], [10.0, 10.0, 60.0, 50.0]).unwrap();
        let back = rebase_warp(&cyl, &box_map([10.0, 10.0, 60.0, 50.0], [20.0, 20.0, 120.0, 100.0]).unwrap(), [20.0, 20.0, 120.0, 100.0]).unwrap();
        assert_eq!(back.style, WarpStyle::Cylinder);
        assert_eq!(back.values, vec![20.0, 100.0, 120.0, 20.0, 0.3, 0.3, 0.5]);
        let arc = Warp::preset(WarpStyle::Arc, 50.0, [0.0, 0.0, 100.0, 100.0]);
        let rebased = rebase_warp(&arc, &m, [0.0, 0.0, 400.0, 200.0]).unwrap();
        assert_eq!((rebased.style, rebased.bend, rebased.bounds), (WarpStyle::Arc, 50.0, [0.0, 0.0, 400.0, 200.0]));
    }
}
