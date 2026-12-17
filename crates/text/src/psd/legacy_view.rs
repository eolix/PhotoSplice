//! Older Reference's text object layouts (`Txt2 /DocumentObjects /TextObjects [ << /View … >> ]`,
//! named keys) in the numbered form of current files (`/1 /1 [ << /1 … >> ]`).
//!
//! Reference draws an unedited type layer from its object's layout, the strike tree of frames,
//! rows, lines, segments and glyph runs it composed when the text was last set; without one it
//! lays the text out again with its current engine, and an old file's type comes out darker
//! (psd-tools text.psd, Reference CS5: 561 pixels). A save that has to rewrite an older block in
//! the current form carries each kept object's layout across with these keys, read from
//! Reference's own conversion of that file: every strike is `/99` its kind (`PC`, `F`, `R`, `L`,
//! `S`, `G` for `PathSelectGroupCharacter`, `FrameStrike`, `RowColStrike`, `LineStrike`,
//! `Segment`, `GlyphStrike`), `/0 << /0 origin >>` its transform and `/1` its bounds (both left out
//! at zero), `/5` how its children proceed (left out at 1) and `/6` its children, then each kind's
//! own fields. Lines drop their leading and em and descender heights, glyph runs their style and
//! invalidation runs, as Reference's conversion does; each glyph adjustment gains the baseline
//! direction, embedding level and complementary font of its style. Anything else (another kind of
//! strike, a key not listed here, adjusted glyphs) makes the layout `None`: the object is then
//! laid out again.

use crate::engine_data::Value as E;

/// The numbered layout (`/0` frames, `/1` lines per paragraph, `/2` strikes) of an older object's
/// `View`, or `None` when it holds anything this conversion doesn't know.
pub fn legacy_layout(view: &E) -> Option<E> {
    only(view, &["Frames", "RenderedData", "Strikes"])?;
    let mut out = Vec::new();
    if let Some(frames) = view.get("Frames") {
        let mut list = Vec::new();
        for f in frames.as_array()? {
            only(f, &["Resource"])?;
            list.push(dict(vec![("0", f.get("Resource")?.clone())]));
        }
        out.push(("0", E::Array(list)));
    }
    if let Some(rendered) = view.get("RenderedData") {
        only(rendered, &["RunArray"])?;
        let mut runs = Vec::new();
        for r in rendered.get("RunArray")?.as_array()? {
            only(r, &["RunData", "Length"])?;
            let data = r.get("RunData")?;
            only(data, &["LineCount"])?;
            runs.push(dict(vec![("0", dict(vec![("1", data.get("LineCount")?.clone())])), ("1", r.get("Length")?.clone())]));
        }
        out.push(("1", dict(vec![("0", E::Array(runs))])));
    }
    if let Some(strikes) = view.get("Strikes") {
        out.push(("2", E::Array(strikes.as_array()?.iter().map(|s| strike(s, 0)).collect::<Option<_>>()?)));
    }
    Some(dict(out))
}

/// The older objects of a `Txt2` that holds only those (`/DocumentObjects /TextObjects`, no
/// numbered `/1 /1`), when every one's layout converts ([`legacy_layout`]); else `None`.
pub fn convertible_legacy_objects(txt2: &E) -> Option<&[E]> {
    if txt2.path(&["1", "1"]).is_some() {
        return None;
    }
    let objects = txt2.path(&["DocumentObjects", "TextObjects"])?.as_array()?;
    objects.iter().all(|o| o.get("View").and_then(legacy_layout).is_some()).then_some(objects)
}

/// The numbered layout of older object `index` of `previous` ([`convertible_legacy_objects`]),
/// when that object still holds `text` (the layer's, `\n` between paragraphs).
pub fn legacy_object_layout(previous: &E, index: usize, text: &str) -> Option<E> {
    let o = convertible_legacy_objects(previous)?.get(index)?;
    let held = o.path(&["Model", "Text"])?.as_str()?;
    (held == format!("{}\r", text.replace('\n', "\r"))).then(|| o.get("View").and_then(legacy_layout)).flatten()
}

/// Strikes nest a handful deep (frame, rows, line, segment, glyphs); a deeper tree is not one.
const MAX_DEPTH: usize = 16;

fn strike(s: &E, depth: usize) -> Option<E> {
    if depth > MAX_DEPTH {
        return None;
    }
    let E::Name(tag) = s.get("StreamTag")? else { return None };
    let (kind, own): (&str, &[&str]) = match tag.as_str() {
        "PathSelectGroupCharacter" => ("PC", &[]),
        "FrameStrike" => ("F", &["Frame"]),
        "RowColStrike" => ("R", &["RowColIndex"]),
        "LineStrike" => ("L", &["Baseline", "Leading", "EMHeight", "DHeight", "SelectionAscent", "SelectionDescent"]),
        "Segment" => ("S", &["Mapping", "FirstCharacterIndexInSegment"]),
        "GlyphStrike" => (
            "G",
            &[
                "Glyphs",
                "GlyphAdjustments",
                "VisualBounds",
                "RenderedBounds",
                "Invalidation",
                "ShadowStylesRun",
                "EndsInCR",
                "SelectionAscent",
                "SelectionDescent",
                "MainDir",
            ],
        ),
        _ => return None,
    };
    let common = ["StreamTag", "Transform", "Bounds", "ChildProcession", "Children"];
    let E::Dict(items) = s else { return None };
    if items.iter().any(|(k, _)| !common.contains(&k.as_str()) && !own.contains(&k.as_str())) {
        return None;
    }
    let mut out: Vec<(&str, E)> = vec![("99", E::Name(kind.into()))];
    let mut field = |key: &'static str, v: Option<&E>| {
        if let Some(v) = v {
            out.push((key, v.clone()));
        }
    };
    match kind {
        "F" => field("10", s.get("Frame")),
        "R" => field("10", s.get("RowColIndex").filter(|v| v.as_f64() != Some(0.0))),
        "L" => {
            field("10", s.get("Baseline").filter(|v| v.as_f64() != Some(0.0)));
            field("14", s.get("SelectionAscent"));
            field("15", s.get("SelectionDescent"));
        }
        "S" => {
            let m = s.get("Mapping")?;
            only(m, &["CharacterCount", "GlyphCount", "WRValid"])?;
            let mut mapping = vec![("0", m.get("CharacterCount")?.clone())];
            if let Some(g) = m.get("GlyphCount") {
                mapping.push(("2", g.clone()));
            }
            if let Some(w) = m.get("WRValid") {
                mapping.push(("5", w.clone()));
            }
            mapping.push(("6", E::Int(0)));
            field("15", Some(&dict(mapping)));
            field("20", s.get("FirstCharacterIndexInSegment"));
        }
        _ => {}
    }
    // The transform's origin and the bounds, left out at zero.
    if let Some(t) = s.get("Transform") {
        only(t, &["Origin"])?;
        if let Some(o) = t.get("Origin").filter(|o| !all_zero(o)) {
            out.push(("0", dict(vec![("0", o.clone())])));
        }
    }
    if let Some(b) = s.get("Bounds").filter(|b| !all_zero(b)) {
        out.push(("1", b.clone()));
    }
    if kind == "G" {
        out.push(("5", s.get("Glyphs")?.clone()));
        if let Some(v) = s.get("VisualBounds") {
            out.push(("8", v.clone()));
        }
        if let Some(v) = s.get("RenderedBounds") {
            out.push(("9", v.clone()));
        }
        out.push(("10", glyph_adjustments(s)?));
        for (named, key) in [("EndsInCR", "11"), ("SelectionAscent", "12"), ("SelectionDescent", "13"), ("MainDir", "20")] {
            if let Some(v) = s.get(named) {
                out.push((key, v.clone()));
            }
        }
        return Some(dict(out));
    }
    if let Some(p) = s.get("ChildProcession").filter(|p| p.as_f64() != Some(1.0)) {
        out.push(("5", p.clone()));
    }
    if let Some(children) = s.get("Children") {
        out.push(("6", E::Array(children.as_array()?.iter().map(|c| strike(c, depth + 1)).collect::<Option<_>>()?)));
    }
    Some(dict(out))
}

/// A glyph run's adjustments (`/0` data, `/1` run lengths): each entry (none adjusted) gains its
/// style's baseline direction (`/4`), embedding level (`/9`) and complementary font (`/10`), the
/// style being the run's one (a run of several styles is not converted).
fn glyph_adjustments(s: &E) -> Option<E> {
    let adj = s.get("GlyphAdjustments")?;
    only(adj, &["Data", "RunLengths"])?;
    let style = match s.get("ShadowStylesRun") {
        Some(run) => match run.get("Data")?.as_array()? {
            [one] => Some(one),
            _ => return None,
        },
        None => None,
    };
    let of = |key: &str, default: i64| style.and_then(|st| st.get(key)).cloned().unwrap_or(E::Int(default));
    let mut data = Vec::new();
    for d in adj.get("Data")?.as_array()? {
        // Adjusted glyphs (their own keys) aren't mapped.
        if !matches!(d, E::Dict(items) if items.is_empty()) {
            return None;
        }
        data.push(dict(vec![("4", of("BaselineDirection", 2)), ("9", of("EmbeddingLevel", 0)), ("10", of("ComplementaryFontIndex", 0))]));
    }
    Some(dict(vec![("0", E::Array(data)), ("1", adj.get("RunLengths")?.clone())]))
}

/// `Some` when `v` is a dictionary whose keys are all in `keys`.
fn only(v: &E, keys: &[&str]) -> Option<()> {
    let E::Dict(items) = v else { return None };
    items.iter().all(|(k, _)| keys.contains(&k.as_str())).then_some(())
}

fn all_zero(v: &E) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(|x| x.as_f64() == Some(0.0)))
}

fn dict(items: Vec<(&str, E)>) -> E {
    E::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_data as ed;

    fn parse(s: &str) -> E {
        ed::parse(s.as_bytes()).expect("engine data")
    }

    /// A one-line layout as Reference CS5 wrote it, and as Reference's conversion of that file
    /// holds it (psd-tools text.psd, its first line), in miniature.
    #[test]
    fn a_legacy_layout_takes_the_numbered_keys() {
        let view = parse(
            "<< /Frames [ << /Resource 0 >> ] /RenderedData << /RunArray [ << /RunData << /LineCount 1 >> /Length 7 >> ] >> \
             /Strikes [ << /StreamTag /PathSelectGroupCharacter /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 0 \
             /Children [ << /StreamTag /FrameStrike /Frame 0 /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 2 \
             /Children [ << /StreamTag /RowColStrike /RowColIndex 0 /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 1 \
             /Children [ << /StreamTag /LineStrike /Baseline 15.6 /Leading 15.6 /EMHeight 13.0 /DHeight 9.3 /SelectionAscent -11.15 /SelectionDescent 4.22 \
             /Transform << /Origin [ 0.0 15.6 ] >> /Bounds [ 0.0 -11.15 0.0 4.22 ] /ChildProcession 1 \
             /Children [ << /StreamTag /Segment /Mapping << /CharacterCount 7 /GlyphCount 0 /WRValid false >> /FirstCharacterIndexInSegment 0 \
             /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 0.0 0.0 0.0 ] /ChildProcession 1 \
             /Children [ << /StreamTag /GlyphStrike /Transform << /Origin [ 0.0 0.0 ] >> /Bounds [ 0.0 -11.15 35.4 4.22 ] /Glyphs [ 47 76 81 ] \
             /GlyphAdjustments << /Data [ << >> ] /RunLengths [ 7 ] >> /VisualBounds [ 0.0 -11.15 35.4 4.22 ] /RenderedBounds [ 0.0 -11.15 35.4 4.22 ] \
             /Invalidation [ 0.0 -11.15 41.6 4.22 ] /ShadowStylesRun << /Data [ << /Index 0 /Font 0 /BaselineDirection 2 /EmbeddingLevel 0 /ComplementaryFontIndex 0 >> ] /RunLengths [ 7 ] >> \
             /EndsInCR true /SelectionAscent -11.15 /SelectionDescent 4.22 /MainDir 0 >> ] >> ] >> ] >> ] >> ] >> ] >> ] >>",
        );
        let want = parse(
            "<< /0 [ << /0 0 >> ] /1 << /0 [ << /0 << /1 1 >> /1 7 >> ] >> \
             /2 [ << /99 /PC /5 0 /6 [ << /99 /F /10 0 /5 2 /6 [ << /99 /R /6 [ << /99 /L /10 15.6 /14 -11.15 /15 4.22 /0 << /0 [ 0.0 15.6 ] >> /1 [ 0.0 -11.15 0.0 4.22 ] \
             /6 [ << /99 /S /15 << /0 7 /2 0 /5 false /6 0 >> /20 0 /6 [ << /99 /G /1 [ 0.0 -11.15 35.4 4.22 ] /5 [ 47 76 81 ] /8 [ 0.0 -11.15 35.4 4.22 ] \
             /9 [ 0.0 -11.15 35.4 4.22 ] /10 << /0 [ << /4 2 /9 0 /10 0 >> ] /1 [ 7 ] >> /11 true /12 -11.15 /13 4.22 /20 0 >> ] >> ] >> ] >> ] >> ] >> ] >>",
        );
        assert_eq!(legacy_layout(&view), Some(want));
    }

    /// Strikes or keys the conversion doesn't know, adjusted glyphs and runs of several styles
    /// give no layout (the object is laid out again), and nothing panics on odd input.
    #[test]
    fn an_unknown_layout_is_none() {
        for s in [
            "<< /Strikes [ << /StreamTag /PathStrike /Children [ ] >> ] >>",
            "<< /Strikes [ << /StreamTag /LineStrike /Kashida 1 >> ] >>",
            "<< /Other 1 >>",
            "<< /Strikes [ << /StreamTag /GlyphStrike /Glyphs [ 1 ] /GlyphAdjustments << /Data [ << /Kern 3 >> ] /RunLengths [ 1 ] >> >> ] >>",
            "<< /Strikes [ << /StreamTag /GlyphStrike /Glyphs [ 1 ] /GlyphAdjustments << /Data [ << >> ] /RunLengths [ 1 ] >> \
             /ShadowStylesRun << /Data [ << /Font 0 >> << /Font 1 >> ] /RunLengths [ 1 1 ] >> >> ] >>",
            "<< /Strikes 3 >>",
            "<< /Frames [ 1 ] >>",
            "[ ]",
        ] {
            assert_eq!(legacy_layout(&parse(s)), None, "{s}");
        }
        // Too deep a tree (built here: the parser caps nesting itself).
        let mut s = dict(vec![("StreamTag", E::Name("RowColStrike".into()))]);
        for _ in 0..40 {
            s = dict(vec![("StreamTag", E::Name("RowColStrike".into())), ("Children", E::Array(vec![s]))]);
        }
        assert_eq!(legacy_layout(&dict(vec![("Strikes", E::Array(vec![s]))])), None);
    }
}
