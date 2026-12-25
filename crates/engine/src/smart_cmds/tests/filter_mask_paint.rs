//! Painting a smart filter mask directly (`"target":"filterMask"`, or the filter mask targeted on
//! the Smart Filters row): the stroke, fill or adjustment and the re-render are one undo step.

use super::*;

fn at(v: &[[f32; 4]], x: i32, y: i32) -> [f32; 4] {
    v[(y * W + x) as usize]
}

/// A blurred smart object (no selection, so no filter mask yet) and the unfiltered composite.
fn blurred(depth: u64) -> (Session, Vec<[f32; 4]>, Vec<[f32; 4]>) {
    let mut s = session(depth);
    paint(&mut s);
    let original = flat(&s);
    convert(&mut s);
    s.execute("filter.blur.gaussianBlur", json!({"radius": 3})).unwrap();
    assert!(active_smart(&s).filter_mask.is_none());
    let filtered = flat(&s);
    (s, original, filtered)
}

#[test]
fn filling_the_filter_mask_hides_the_filter_there_in_one_step() {
    for depth in DEPTHS {
        let (mut s, original, filtered) = blurred(depth);
        s.execute("select.rect", json!({"x": 0, "y": 0, "width": 16, "height": 48})).unwrap();
        s.execute("edit.fill", json!({"color": "#000000", "target": "filterMask"})).unwrap();
        let mask = active_smart(&s).filter_mask.expect("made on first edit");
        assert_eq!(mask.surface.sample_channel(30, 20, 0), 1.0, "white where not filled ({depth}-bit)");
        assert_eq!(mask.surface.sample_channel(6, 20, 0), 0.0);
        let px = flat(&s);
        assert!(max_diff(&[at(&px, 6, 20)], &[at(&original, 6, 20)]) < 1e-3, "black: unfiltered ({depth}-bit)");
        assert_eq!(at(&px, 30, 20), at(&filtered, 30, 20), "white: filtered ({depth}-bit)");
        // One step: undo takes the mask and its rendering back together.
        s.execute("edit.undo", json!({})).unwrap();
        assert!(active_smart(&s).filter_mask.is_none());
        assert_eq!(flat(&s), filtered);
        s.execute("edit.redo", json!({})).unwrap();
        assert_eq!(flat(&s), px);
    }
}

#[test]
fn the_targeted_filter_mask_takes_adjustments_and_strokes() {
    let (mut s, original, filtered) = blurred(16);
    s.execute("channel.target", json!({"channel": "filterMask"})).unwrap();
    assert_eq!(s.active().unwrap().channel_view.target, crate::channel_cmds::ChannelTarget::FilterMask);
    assert!(s.tools.mask_targeted, "mask colours, as for a layer mask");
    // ⌘I with the filter mask targeted inverts it, not the pixels or a new smart filter.
    s.execute("image.adjustments.invert", json!({})).unwrap();
    let sm = active_smart(&s);
    assert_eq!(sm.smart_filters.len(), 1);
    assert_eq!(sm.filter_mask.as_ref().unwrap().surface.sample_channel(30, 20, 0), 0.0);
    assert!(max_diff(&flat(&s), &original) < 1e-3, "an all-black mask hides the filter everywhere");
    // A white stroke brings the filter back where it passes.
    s.execute("paint.stroke", json!({"points": [[30, 10], [30, 30]], "color": "#ffffff", "size": 9, "hardness": 1.0})).unwrap();
    let px = flat(&s);
    assert!(max_diff(&[at(&px, 30, 20)], &[at(&filtered, 30, 20)]) < 1e-3, "filtered under the stroke");
    assert!(max_diff(&[at(&px, 5, 20)], &[at(&original, 5, 20)]) < 1e-3, "unfiltered elsewhere");
    assert_eq!(active_smart(&s).smart_filters.len(), 1);
    // ⌘-click on the thumbnail: the mask loads as a selection.
    s.execute("select.loadSelection", json!({"channel": "filterMask"})).unwrap();
    let sel = s.active().unwrap().doc.selection.clone().unwrap();
    assert!(sel.sample_channel(30, 20, 0) > 0.99 && sel.sample_channel(5, 20, 0) < 0.01);
}

#[test]
fn filter_mask_targets_refuse_layers_without_one() {
    let mut s = session(8);
    paint(&mut s);
    // A pixel layer, then a smart object without smart filters: no filter mask to edit.
    for _ in 0..2 {
        assert!(s.execute("edit.fill", json!({"color": "#000000", "target": "filterMask"})).is_err());
        assert!(s.execute("paint.stroke", json!({"points": [[4, 4], [8, 8]], "target": "filterMask"})).is_err());
        assert!(s.execute("channel.target", json!({"channel": "filterMask"})).is_err());
        assert!(s.execute("select.loadSelection", json!({"channel": "filterMask"})).is_err());
        convert(&mut s);
    }
    s.execute("filter.blur.gaussianBlur", json!({"radius": 2})).unwrap();
    // A filter mask moves with its smart object, never by itself.
    s.execute("select.rect", json!({"x": 0, "y": 0, "width": 16, "height": 16})).unwrap();
    assert!(s.execute("select.float", json!({"dx": 3, "dy": 0, "target": "filterMask"})).is_err());
    let before = active_smart(&s);
    assert!(s.execute("edit.copy", json!({"target": "filterMask"})).is_ok(), "an unedited filter mask copies as white");
    assert_eq!(active_smart(&s), before, "copying changes nothing");
}
