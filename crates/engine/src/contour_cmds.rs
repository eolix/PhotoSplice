//! The user's contour library: the contour picker of the Layer Style dialog lists these after the
//! built-in contours (Reference's picker and its Contour Editor › New…, Load Contours…, Save
//! Contours…, Replace Contours…, Reset Contours). Contours are curves in the `contour` param form
//! (`crate::layer_style::contour_param`); `.shc` files are read and written through
//! `photosplice_psd::shc`.

use serde_json::{Value, json};

use crate::commands::CommandSpec;
use crate::layer_style::{contour_from_param, contour_param};
use crate::presets::{always, bad, str_param};
use crate::{Result, Session};
use photosplice_doc::Contour;

/// Most contours the library holds.
pub const MAX_CONTOURS: usize = 1000;
/// Longest contour name kept (characters).
const MAX_NAME: usize = 255;

/// The user's contours from saved preferences: each a `contour` param; unusable entries, the
/// built-in Linear and anything past [`MAX_CONTOURS`] are dropped.
pub(crate) fn load(v: &Value) -> Vec<Contour> {
    v.as_array().map_or_else(Vec::new, |a| a.iter().filter_map(contour_from_param).filter(|c| !matches!(c, Contour::Linear)).take(MAX_CONTOURS).collect())
}

fn name_of(c: &Contour) -> &str {
    match c {
        Contour::Linear => "Linear",
        Contour::Custom { name, .. } => name,
    }
}

fn renamed(c: Contour, name: &str) -> Contour {
    match c {
        Contour::Custom { points, corners, .. } => Contour::Custom { name: name.into(), points, corners },
        Contour::Linear => Contour::Linear,
    }
}

/// A name not yet in the library: `want`, else `want 2`, `want 3`, ….
fn unique(lib: &[Contour], want: &str) -> String {
    let taken = |n: &str| lib.iter().any(|c| name_of(c) == n);
    if !taken(want) {
        return want.into();
    }
    (2..).map(|i| format!("{want} {i}")).find(|n| !taken(n)).unwrap_or_else(|| want.into())
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_NAME).collect()
}

fn list(s: &mut Session, _: &Value) -> Result<Value> {
    let builtin: Vec<&str> = crate::layer_style::CONTOURS.iter().map(|(n, _)| *n).collect();
    let user: Vec<Value> = s.presets.contours.iter().map(contour_param).collect();
    Ok(json!({"builtin": builtin, "user": user}))
}

fn add(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "contour.presets.add";
    let curve = p.get("contour").ok_or_else(|| bad(CMD, "missing `contour`"))?;
    let c = contour_from_param(curve).ok_or_else(|| bad(CMD, "`contour` must be a built-in contour's name or a curve {name, points, corners}"))?;
    if matches!(c, Contour::Linear) {
        return Err(bad(CMD, "Linear is built in"));
    }
    if s.presets.contours.len() >= MAX_CONTOURS {
        return Err(bad(CMD, format!("the library holds at most {MAX_CONTOURS} contours")));
    }
    let want = match str_param(p, "name") {
        Some(n) => clip(n),
        None if name_of(&c) == "Custom" || name_of(&c).trim().is_empty() => format!("Contour {}", s.presets.contours.len() + 1),
        None => clip(name_of(&c)),
    };
    let name = unique(&s.presets.contours, &want);
    s.presets.contours.push(renamed(c, &name));
    s.presets_changed();
    Ok(json!({"name": name, "count": s.presets.contours.len()}))
}

fn delete(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "contour.presets.delete";
    let name = str_param(p, "name").ok_or_else(|| bad(CMD, "missing `name`"))?;
    let i = s.presets.contours.iter().position(|c| name_of(c) == name).ok_or_else(|| bad(CMD, format!("no contour \"{name}\"")))?;
    s.presets.contours.remove(i);
    s.presets_changed();
    Ok(json!({"deleted": name, "count": s.presets.contours.len()}))
}

/// Load Contours… (appends) and Replace Contours… (`"mode": "replace"`).
fn import(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "contour.presets.load";
    let replace = match str_param(p, "mode").unwrap_or("append") {
        "append" => false,
        "replace" => true,
        m => return Err(bad(CMD, format!("unknown mode `{m}` (append|replace)"))),
    };
    let (bytes, _) = crate::preset_import_cmds::file_bytes(p, CMD, ".shc contour file")?;
    let read = crate::layer_style::contours_from_shc(&bytes).map_err(|e| bad(CMD, e.to_string()))?;
    let mut lib = if replace { Vec::new() } else { s.presets.contours.clone() };
    let mut names = Vec::new();
    for v in read {
        let Some(c) = contour_from_param(&v).filter(|c| !matches!(c, Contour::Linear)) else { continue };
        if lib.len() >= MAX_CONTOURS {
            return Err(bad(CMD, format!("the library holds at most {MAX_CONTOURS} contours")));
        }
        let name = unique(&lib, &clip(name_of(&c)));
        names.push(name.clone());
        lib.push(renamed(c, &name));
    }
    s.presets.contours = lib;
    s.presets_changed();
    Ok(json!({"loaded": names, "count": s.presets.contours.len()}))
}

/// Save Contours…: the whole library to one `.shc` file (or base64 `data` without a path).
fn export(s: &mut Session, p: &Value) -> Result<Value> {
    const CMD: &str = "contour.presets.save";
    if s.presets.contours.is_empty() {
        return Err(bad(CMD, "no contours to save"));
    }
    let shc: Vec<photosplice_psd::shc::ShcContour> = s
        .presets
        .contours
        .iter()
        .filter_map(|c| match c {
            Contour::Custom { name, points, .. } => Some(photosplice_psd::shc::ShcContour {
                name: name.clone(),
                points: points
                    .iter()
                    .enumerate()
                    .map(|(i, q)| photosplice_psd::shc::ShcPoint { input: q.input * 255.0, output: q.output * 255.0, continuous: !c.is_corner(i) })
                    .collect(),
            }),
            Contour::Linear => None,
        })
        .collect();
    let bytes = photosplice_psd::shc::write(&shc).map_err(|e| bad(CMD, format!("can't write the contours: {e}")))?;
    let mut out = json!({"count": shc.len(), "bytes": bytes.len()});
    match str_param(p, "path") {
        Some(path) => {
            crate::file_cmds::write_file(path, &bytes)?;
            out["path"] = json!(path);
        }
        None => out["data"] = json!(photosplice_paint::tile::b64_encode(&bytes)),
    }
    Ok(out)
}

fn reset(s: &mut Session, _: &Value) -> Result<Value> {
    s.presets.contours.clear();
    s.presets_changed();
    Ok(json!({"count": 0}))
}

fn has_contours(s: &Session) -> std::result::Result<(), String> {
    if s.presets.contours.is_empty() { Err("the contour library is empty".into()) } else { Ok(()) }
}

pub fn specs() -> Vec<CommandSpec> {
    let spec = |id: &'static str,
                label: &'static str,
                params: &'static str,
                enabled: fn(&Session) -> std::result::Result<(), String>,
                run: fn(&mut Session, &Value) -> Result<Value>,
                journal: bool| CommandSpec { id, label, menu: &[], shortcut: None, params, enabled, run, journal };
    vec![
        spec("contour.presets.list", "Contours", r##"{} → {builtin:[names],user:[contour params]}"##, always, list, false),
        spec(
            "contour.presets.add",
            "New Contour…",
            r##"{"contour":name|{name?,points:[[input,output] 0..1, 2..=MAX],corners:[bool]?},"name":str?=the curve's (else "Contour N"; made unique)} → {name,count}"##,
            always,
            add,
            true,
        ),
        spec("contour.presets.delete", "Delete Contour", r##"{"name":str} → {deleted,count}"##, has_contours, delete, true),
        spec(
            "contour.presets.load",
            "Load Contours…",
            r##"{"path":".shc file"?,"data":base64 bytes?,"mode":"append|replace"="append"} → {loaded:[names],count}"##,
            always,
            import,
            true,
        ),
        spec(
            "contour.presets.save",
            "Save Contours…",
            r##"{"path":".shc file"? (else base64 `data` comes back)} → {count,bytes,path|data}"##,
            has_contours,
            export,
            false,
        ),
        spec("contour.presets.reset", "Reset Contours", r##"{} → {count:0} (removes the user's contours; the built-in ones stay)"##, always, reset, true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(name: &str) -> Value {
        json!({"name": name, "points": [[0.0, 0.0], [0.5, 0.9], [1.0, 0.2]], "corners": [false, true, false]})
    }

    /// New, delete, save and load (append and replace) through `.shc`, names kept unique; the
    /// library persists with the presets.
    #[test]
    fn the_contour_library_round_trips() {
        let mut s = Session::new();
        assert_eq!(s.execute("contour.presets.add", json!({"contour": curve("Peak")})).unwrap()["name"], "Peak");
        assert_eq!(s.execute("contour.presets.add", json!({"contour": curve("Peak")})).unwrap()["name"], "Peak 2");
        assert_eq!(s.execute("contour.presets.add", json!({"contour": curve("Custom")})).unwrap()["name"], "Contour 3");
        let saved = s.execute("contour.presets.save", json!({})).unwrap();
        let data = saved["data"].as_str().unwrap().to_string();
        assert_eq!(saved["count"], 3);
        s.execute("contour.presets.delete", json!({"name": "Peak 2"})).unwrap();
        assert_eq!(s.presets.contours.len(), 2);
        let loaded = s.execute("contour.presets.load", json!({"data": data})).unwrap();
        assert_eq!(loaded["loaded"], json!(["Peak 2", "Peak 2 2", "Contour 3 2"]));
        s.execute("contour.presets.load", json!({"data": data, "mode": "replace"})).unwrap();
        let names: Vec<&str> = s.presets.contours.iter().map(name_of).collect();
        assert_eq!(names, ["Peak", "Peak 2", "Contour 3"]);
        // The corner survives the file.
        assert!(s.presets.contours[0].is_corner(1) && !s.presets.contours[0].is_corner(0));
        let mut t = Session::new();
        t.load_presets_json(s.presets.to_json(&s));
        assert_eq!(t.presets.contours, s.presets.contours);
        s.execute("contour.presets.reset", json!({})).unwrap();
        assert!(s.presets.contours.is_empty());
    }

    /// A contour file as Reference writes them names its contours `$$$/…=Display Name`: they
    /// load under the display name.
    #[test]
    fn reference_named_contours_load_by_display_name() {
        let shc = photosplice_psd::shc::write(&[photosplice_psd::shc::ShcContour {
            name: "$$$/Presets/Contours/Contours_shc/ConeAsymmetrical=Cone - Asymmetrical".into(),
            points: vec![
                photosplice_psd::shc::ShcPoint { input: 0.0, output: 0.0, continuous: true },
                photosplice_psd::shc::ShcPoint { input: 90.0, output: 255.0, continuous: false },
                photosplice_psd::shc::ShcPoint { input: 255.0, output: 0.0, continuous: true },
            ],
        }])
        .unwrap();
        let mut s = Session::new();
        let r = s.execute("contour.presets.load", json!({"data": photosplice_paint::tile::b64_encode(&shc)})).unwrap();
        assert_eq!(r["loaded"], json!(["Cone - Asymmetrical"]));
        assert!(s.presets.contours[0].is_corner(1));
    }

    /// Bad params are errors, never panics; a hostile saved blob loads what it can.
    #[test]
    fn bad_params_are_refused() {
        let mut s = Session::new();
        for p in [json!({}), json!({"contour": "Linear"}), json!({"contour": "Nope"}), json!({"contour": {"points": [[0, 0]]}}), json!({"contour": 7})] {
            assert!(s.execute("contour.presets.add", p.clone()).is_err(), "{p}");
        }
        assert!(s.execute("contour.presets.delete", json!({"name": "x"})).is_err());
        assert!(s.execute("contour.presets.save", json!({})).is_err());
        assert!(s.execute("contour.presets.load", json!({"data": "bm90IGEgZmlsZQ=="})).is_err());
        assert!(s.execute("contour.presets.load", json!({"data": "", "mode": "sideways"})).is_err());
        assert_eq!(load(&json!([curve("A"), 5, "Linear", {"points": []}, curve("B")])).len(), 2);
        assert!(load(&json!("junk")).is_empty());
    }
}
