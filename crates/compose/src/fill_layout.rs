//! Gradient fill layer geometry.
//!
//! Photoshop lays a gradient fill layer's Linear and Reflected gradients out between whole-pixel
//! end points: the chord through the frame's centre along the angle (as [`effects::gradient_t`])
//! ends at points truncated to the pixel grid. On large frames that is invisible, on small ones it
//! changes the effective angle: a 30° Reflected fill on a 4 × 4 canvas ends at the corner
//! `(4, 0)` instead of `(4, 0.845)` and renders as a 45° one (fitted on the psd-tools `colormodes`
//! files, whose 16/32-bit versions store no fill pixels).
//!
//! The snapped end points are expressed as the angle / scale / centre offset that
//! [`effects::gradient_t`] (and the GPU's `gradient_t`) already take, so both compositors share
//! one layout.

use photosplice_doc::GradientStyle;
use photosplice_geom::Rect;

use crate::effects;

/// Effective `(angle, scale, centre offset)` for a gradient fill with `style`, `angle` (degrees)
/// and `scale` laid out in `frame`.
pub fn fill_gradient_layout(style: GradientStyle, angle: f32, scale: f32, frame: Rect) -> (f32, f32, (f32, f32)) {
    gradient_layout(style, angle, scale, (0.0, 0.0), frame)
}

/// [`fill_gradient_layout`] for a gradient centred `offset` (a fraction of the frame) off the
/// frame's centre: layer-effect gradients (overlays, gradient glows and strokes) snap the same
/// way (psd-tools layer_effects: an 87° overlay on a 600 × 60 text line runs along (3, 60), i.e.
/// 87.14°).
pub use photosplice_vector::gradient::gradient_layout;

/// Gradient parameter `t` of a gradient fill at pixel centre `(x, y)` (see [`fill_gradient_layout`]).
pub fn fill_gradient_t(style: GradientStyle, angle: f32, scale: f32, reverse: bool, frame: Rect, x: f32, y: f32) -> f32 {
    let (a, s, o) = fill_gradient_layout(style, angle, scale, frame);
    effects::gradient_t(style, a, s, reverse, o, frame, x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(style: GradientStyle, angle: f32, frame: Rect) -> Vec<f32> {
        let mut v = Vec::new();
        for y in frame.y0..frame.y1 {
            for x in frame.x0..frame.x1 {
                v.push(fill_gradient_t(style, angle, 1.0, false, frame, x as f32 + 0.5, y as f32 + 0.5));
            }
        }
        v
    }

    #[test]
    fn small_reflected_30_degrees_snaps_to_the_corner() {
        // Photoshop's 4 × 4 30° Reflected fill: t = |x − y| / 4.
        let t = grid(GradientStyle::Reflected, 30.0, Rect::new(0, 0, 4, 4));
        for y in 0..4 {
            for x in 0..4 {
                let want = (x as f32 - y as f32).abs() / 4.0;
                assert!((t[y * 4 + x] - want).abs() < 1e-4, "({x},{y}) {} vs {want}", t[y * 4 + x]);
            }
        }
    }

    #[test]
    fn exact_layouts_are_unchanged() {
        for (style, angle, frame) in [
            (GradientStyle::Linear, 90.0, Rect::new(0, 0, 33, 20)),
            (GradientStyle::Linear, 0.0, Rect::new(-5, 3, 40, 17)),
            (GradientStyle::Reflected, 45.0, Rect::new(0, 0, 32, 32)),
            (GradientStyle::Linear, -90.0, Rect::new(10, 10, 210, 210)),
        ] {
            for y in [frame.y0, (frame.y0 + frame.y1) / 2, frame.y1 - 1] {
                for x in [frame.x0, (frame.x0 + frame.x1) / 2, frame.x1 - 1] {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let a = fill_gradient_t(style, angle, 1.0, false, frame, px, py);
                    let b = effects::gradient_t(style, angle, 1.0, false, (0.0, 0.0), frame, px, py);
                    assert!((a - b).abs() < 1e-3, "{style:?} {angle} {frame:?} ({x},{y}): {a} vs {b}");
                }
            }
        }
    }

    #[test]
    fn offset_centres_snap_like_the_frame_centre() {
        // A zero offset is the plain layout exactly.
        let f = Rect::new(0, 0, 7, 5);
        for style in [GradientStyle::Linear, GradientStyle::Reflected] {
            assert_eq!(gradient_layout(style, 30.0, 1.0, (0.0, 0.0), f), fill_gradient_layout(style, 30.0, 1.0, f));
        }
        // Moving the centre by whole pixels moves the snapped layout by the same pixels.
        let big = Rect::new(0, 0, 40, 20);
        let (a0, s0, o0) = gradient_layout(GradientStyle::Linear, 30.0, 0.5, (0.0, 0.0), big);
        let (a1, s1, o1) = gradient_layout(GradientStyle::Linear, 30.0, 0.5, (0.25, -0.1), big);
        assert!((a0 - a1).abs() < 1e-4 && (s0 - s1).abs() < 1e-4, "{a0} {a1} {s0} {s1}");
        assert!((o1.0 - o0.0 - 0.25).abs() < 1e-4 && (o1.1 - o0.1 + 0.1).abs() < 1e-4, "{o0:?} {o1:?}");
        // Non-snapping styles and bad offsets pass through.
        assert_eq!(gradient_layout(GradientStyle::Angle, 30.0, 1.0, (0.2, 0.1), big), (30.0, 1.0, (0.2, 0.1)));
        let (_, _, o) = gradient_layout(GradientStyle::Linear, 30.0, 1.0, (f32::NAN, 0.0), big);
        assert!(o.0.is_nan());
    }

    /// Radial gradients sit on the pixel holding the frame's centre with a whole-pixel radius
    /// vector (photosplice_vector::gradient::radial_layout). Reference kits radial-layout (layer
    /// effect overlays) and radial-fills (fill layers): (frame, angle, scale) → (centre, radius).
    #[test]
    fn radial_layout_matches_reference() {
        // (frame, angle, scale, centre, radius)
        type Case = (Rect, f32, f32, (f32, f32), f32);
        let cases: [Case; 9] = [
            (Rect::new(20, 20, 60, 39), 90.0, 1.12, (40.5, 29.5), 10.0),
            (Rect::new(20, 20, 59, 39), 0.0, 1.0, (39.5, 29.5), 20.0),
            (Rect::new(20, 20, 59, 39), 45.0, 1.0, (39.5, 29.5), 10f32.hypot(9.0)),
            (Rect::new(20, 20, 60, 39), 45.0, 1.0, (40.5, 29.5), 9.0 * std::f32::consts::SQRT_2),
            (Rect::new(20, 20, 61, 41), 0.0, 1.5, (40.5, 30.5), 30.0),
            (Rect::new(0, 0, 160, 120), 30.0, 1.0, (80.5, 60.5), 80f32.hypot(47.0)),
            (Rect::new(0, 0, 160, 120), 30.0, 1.12, (80.5, 60.5), 89f32.hypot(51.0)),
            (Rect::new(0, 0, 161, 121), 0.0, 1.0, (80.5, 60.5), 81.0),
            (Rect::new(0, 0, 161, 121), 45.0, 1.0, (80.5, 60.5), 61f32.hypot(60.0)),
        ];
        for (f, angle, scale, centre, radius) in cases {
            let (a, s, o) = gradient_layout(GradientStyle::Radial, angle, scale, (0.0, 0.0), f);
            let (w, h) = (f.width() as f32, f.height() as f32);
            let c = (f.x0 as f32 + w / 2.0 + o.0 * w, f.y0 as f32 + h / 2.0 + o.1 * h);
            let r = s * photosplice_vector::gradient::gradient_units(a, w, h).1 / 2.0;
            assert!((c.0 - centre.0).abs() < 1e-3 && (c.1 - centre.1).abs() < 1e-3, "{f:?} {angle} {scale}: centre {c:?}");
            assert!((r - radius).abs() < 1e-3, "{f:?} {angle} {scale}: radius {r} vs Reference {radius}");
            // The pixel holding the centre starts the gradient.
            let t = crate::effects::gradient_t(GradientStyle::Radial, a, s, false, o, f, centre.0, centre.1);
            assert!(t < 1e-4, "{t}");
        }
    }

    /// Off 100 %, Linear and Reflected gradients run along the half vector with each component
    /// truncated, about the middle of the pixel holding the frame's centre. Reference kit
    /// linear-snap (black→white overlays): (frame, angle, scale, pixel, Reference's level).
    #[test]
    fn scaled_linear_layout_matches_reference() {
        type Case = (Rect, f32, f32, (i32, i32), f32);
        let cases: [Case; 14] = [
            // 40 × 19 at 87° and 50 %: (0.25, −4.75) runs as (0, −4), straight up.
            (Rect::new(21, 20, 61, 39), 87.0, 0.5, (41, 25), 255.0),
            (Rect::new(21, 20, 61, 39), 87.0, 0.5, (41, 27), 191.0),
            (Rect::new(21, 20, 61, 39), 87.0, 0.5, (41, 29), 128.0),
            (Rect::new(21, 20, 61, 39), 87.0, 0.5, (41, 31), 64.0),
            (Rect::new(21, 20, 61, 39), 87.0, 0.5, (30, 33), 0.0),
            (Rect::new(21, 20, 62, 41), 20.0, 0.5, (31, 30), 11.0),
            (Rect::new(21, 20, 62, 41), 20.0, 0.5, (36, 30), 69.0),
            (Rect::new(21, 20, 62, 41), 20.0, 0.5, (41, 30), 128.0),
            (Rect::new(21, 20, 62, 41), 20.0, 0.5, (46, 30), 186.0),
            (Rect::new(21, 20, 62, 41), 20.0, 0.5, (41, 25), 145.0),
            (Rect::new(21, 20, 54, 65), -45.0, 1.3, (30, 35), 85.0),
            (Rect::new(21, 20, 54, 65), -45.0, 1.3, (37, 42), 128.0),
            (Rect::new(21, 20, 54, 65), -45.0, 1.3, (44, 49), 170.0),
            (Rect::new(21, 20, 54, 65), -45.0, 1.3, (25, 30), 55.0),
        ];
        for (f, angle, scale, (x, y), want) in cases {
            let (a, s, o) = gradient_layout(GradientStyle::Linear, angle, scale, (0.0, 0.0), f);
            let t = crate::effects::gradient_t(GradientStyle::Linear, a, s, false, o, f, x as f32 + 0.5, y as f32 + 0.5);
            assert!((t * 255.0 - want).abs() < 1.0, "{f:?} {angle}° {scale}: ({x}, {y}) {} vs Reference {want}", t * 255.0);
        }
        // Reflected runs the same vector either side of the centre.
        let f = Rect::new(21, 20, 61, 39);
        let (a, s, o) = gradient_layout(GradientStyle::Reflected, 87.0, 0.5, (0.0, 0.0), f);
        for (y, want) in [(25, 1.0), (27, 0.5), (29, 0.0), (31, 0.5), (33, 1.0)] {
            let t = crate::effects::gradient_t(GradientStyle::Reflected, a, s, false, o, f, 41.5, y as f32 + 0.5);
            assert!((t - want).abs() < 1e-4, "{y}: {t}");
        }
        // A vector that truncates to nothing leaves the gradient as it was.
        assert_eq!(gradient_layout(GradientStyle::Linear, 30.0, 0.02, (0.0, 0.0), f), (30.0, 0.02, (0.0, 0.0)));
    }

    #[test]
    fn large_frames_barely_move_and_bad_input_is_harmless() {
        let f = Rect::new(0, 0, 3000, 2000);
        let (a, s, o) = fill_gradient_layout(GradientStyle::Linear, 30.0, 1.0, f);
        assert!((a - 30.0).abs() < 0.05 && (s - 1.0).abs() < 1e-3 && o.0.abs() < 1e-3 && o.1.abs() < 1e-3);
        for (ang, sc) in [(f32::NAN, 1.0), (30.0, f32::INFINITY), (30.0, 0.0), (1e30, 1.0)] {
            let t = fill_gradient_t(GradientStyle::Linear, ang, sc, false, Rect::new(0, 0, 4, 4), 1.5, 1.5);
            assert!(t.is_nan() || (0.0..=1.0).contains(&t));
        }
        assert_eq!(fill_gradient_layout(GradientStyle::Diamond, 30.0, 1.0, f), (30.0, 1.0, (0.0, 0.0)));
        for (ang, sc) in [(f32::NAN, 1.0), (30.0, f32::INFINITY), (30.0, 0.0), (1e30, 1.0)] {
            let (a, s, o) = fill_gradient_layout(GradientStyle::Radial, ang, sc, Rect::new(0, 0, 4, 4));
            let t = crate::effects::gradient_t(GradientStyle::Radial, a, s, false, o, Rect::new(0, 0, 4, 4), 1.5, 1.5);
            assert!(t.is_nan() || (0.0..=1.0).contains(&t));
        }
    }
}
