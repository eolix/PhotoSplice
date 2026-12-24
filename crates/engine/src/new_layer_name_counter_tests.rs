//! Upstream #17366: the default "Layer N" for `layer.new.layer` without a name counts up from the
//! highest top-level layer named exactly "Layer <number>", instead of taking the first free number.
//!
//! Not measured in the issue: whether numbered layers inside groups count. They don't raise the
//! count, but a nested layer already holding the suggested name moves it to the next free number.
//! Layer from Background keeps its own lowest-free rule.

use photosplice_doc::LayerId;
use serde_json::json;

use crate::Session;

fn doc(s: &Session) -> &photosplice_doc::Document {
    &s.active().unwrap().doc
}

fn session() -> Session {
    let mut s = Session::new();
    s.execute("file.new", json!({"width": 40, "height": 30})).unwrap();
    s
}

/// A document with top-level layers named `others` above its Background, then `layer.new.layer`
/// without a name: the name the made layer ends with.
fn default_name(others: &[&str]) -> String {
    let mut s = session();
    for n in others {
        s.execute("layer.new.layer", json!({ "name": n })).unwrap();
    }
    s.execute("layer.new.layer", json!({})).unwrap();
    doc(&s).layers.last().unwrap().name.clone()
}

#[test]
fn the_default_counts_up_from_the_highest_layer_n() {
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["Red"], "Layer 1"),
        (vec!["Layer 1", "Layer 2"], "Layer 3"),
        (vec!["Layer 7"], "Layer 8"),
        (vec!["Layer 1", "Layer 7"], "Layer 8"),
        (vec!["Layer 2", "Layer 5"], "Layer 6"),
    ];
    for (others, want) in cases {
        assert_eq!(default_name(&others), want, "other layers: {others:?}");
    }
}

/// Measured in the issue: after deleting Layer 2 and renaming Layer 1 to Layer 7, the next layer
/// takes Layer 8, not Layer 1 or Layer 2.
#[test]
fn deleting_and_renaming_moves_the_counter_up() {
    let mut s = session();
    s.execute("layer.new.layer", json!({ "name": "Layer 1" })).unwrap();
    let second = s.execute("layer.new.layer", json!({ "name": "Layer 2" })).unwrap()["layer"].as_u64().unwrap();
    s.execute("layer.delete", json!({ "layer": second })).unwrap();
    let first = doc(&s).layers.iter().find(|l| l.name == "Layer 1").unwrap().id;
    s.execute("layer.setProps", json!({ "layer": first.0, "name": "Layer 7" })).unwrap();
    s.execute("layer.new.layer", json!({})).unwrap();
    assert_eq!(doc(&s).layers.last().unwrap().name, "Layer 8");
}

#[test]
fn names_that_are_not_exactly_layer_number_do_not_count() {
    let others = vec!["Layer 3 copy", "layer 4", "Layer x", "Red"];
    assert_eq!(default_name(&others), "Layer 1", "only exact \"Layer <number>\" names count");
}

/// A group holding "Layer 7" leaves the default at "Layer 1"; layers made one after another
/// inside a group still get distinct names.
#[test]
fn numbered_layers_inside_a_group_do_not_raise_the_count() {
    let mut s = session();
    // A group holding "Layer 7", that layer active, so new layers land beside it in the group.
    let nested = s
        .edit("setup", |doc, active| {
            let inner = photosplice_doc::Layer::raster("Layer 7", doc.pixel_format());
            let id = inner.id;
            doc.insert_above(*active, photosplice_doc::Layer::group("G", vec![inner]));
            *active = Some(id);
            Ok(id)
        })
        .unwrap();
    assert_eq!(doc(&s).path_of(nested).map(|p| p.len()), Some(2), "Layer 7 sits inside the group");
    let made = LayerId(s.execute("layer.new.layer", json!({})).unwrap()["layer"].as_u64().unwrap());
    assert_eq!(doc(&s).layer(made).unwrap().name, "Layer 1", "the nested Layer 7 does not lift the suggestion");
    let next = LayerId(s.execute("layer.new.layer", json!({})).unwrap()["layer"].as_u64().unwrap());
    assert_eq!(doc(&s).path_of(next).map(|p| p.len()), Some(2));
    assert_eq!(doc(&s).layer(next).unwrap().name, "Layer 2", "no duplicate of the nested Layer 1");
}

/// Layer from Background keeps its own lowest-free name.
#[test]
fn layer_from_background_keeps_the_lowest_free_name() {
    let mut s = session();
    let bg = doc(&s).layers[0].id;
    s.execute("layer.new.layer", json!({ "name": "Layer 7" })).unwrap();
    s.execute("layer.new.layerFromBackground", json!({})).unwrap();
    assert_eq!(doc(&s).layer(bg).unwrap().name, "Layer 0", "the highest Layer N does not move this command's counter");
}
