//! Spot inks over an RGB or CMYK document as Reference shows them on the canvas and Merge Spot
//! Channel bakes them in ([`photosplice_compose::spot`]): coverage through the Spot dot gain,
//! then each ink in linear light (RGB) or in each ink channel's dot-gained reflectance (CMYK),
//! in channel order.

use photosplice_cms::{Builtin, TransformOptions};
use photosplice_color::{Color, ColorMode};
use photosplice_doc::Document;

use crate::color_cmds::ColorSettings;
use crate::{EngineError, Result};

/// The Spot dot gain of the colour settings, as a gamma. Reference's presets pair it with the
/// working gray: Dot Gain 15 % in Europe, 20 % in North America (and the other presets).
pub fn dot_gain_gamma(settings: &ColorSettings) -> f32 {
    if settings.working_gray == Builtin::DotGain15Compat.id() {
        photosplice_compose::spot::DOT_GAIN_15_GAMMA
    } else {
        photosplice_compose::spot::DOT_GAIN_20_GAMMA
    }
}

/// One ink to print: its display colour, solidity and channel values (1 = solid), one per pixel.
pub struct Ink<'a> {
    pub color: Color,
    pub solidity: f32,
    pub values: &'a [f32],
}

fn linear_options() -> TransformOptions {
    TransformOptions { intent: photosplice_cms::Intent::RelativeColorimetric, bpc: false, precise_float: true }
}

/// Prints `inks` on `px`, the RGB document `doc`'s own colours (straight RGBA, opaque), in
/// order. Errors for other modes (the measured model is RGB's) and when the profiles fail.
pub fn print(doc: &Document, gamma: f32, px: &mut [[f32; 4]], inks: &[Ink<'_>]) -> Result<()> {
    if doc.mode != ColorMode::Rgb {
        return Err(EngineError::Other("spot inks are printed over RGB documents".into()));
    }
    let inks: Vec<&Ink<'_>> = inks.iter().filter(|ink| ink.values.len() >= px.len()).collect();
    if inks.is_empty() || px.is_empty() {
        return Ok(());
    }
    let profile = crate::color_cmds::document_profile(doc);
    let linear = Builtin::LinearSrgb.profile();
    let cms = |e: photosplice_cms::CmsError| EngineError::Other(format!("spot inks: {e}"));
    let to_linear = photosplice_cms::transform::cached(&profile, linear, linear_options()).map_err(cms)?;
    let from_linear = photosplice_cms::transform::cached(linear, &profile, linear_options()).map_err(cms)?;
    let ink_to_linear = photosplice_cms::transform::cached(Builtin::Srgb.profile(), linear, linear_options()).map_err(cms)?;
    let mut buf: Vec<f32> = px.iter().flat_map(|p| [p[0], p[1], p[2], p[3]]).collect();
    to_linear.apply(&mut buf, 4);
    for ink in inks {
        let c = ink.color.to_rgb();
        let mut c = [c[0], c[1], c[2], 1.0];
        ink_to_linear.apply(&mut c, 4);
        let c = [c[0], c[1], c[2]];
        for (p, &v) in buf.chunks_exact_mut(4).zip(ink.values) {
            let k = photosplice_compose::spot::ink_coverage(v, gamma);
            if k <= 0.0 {
                continue;
            }
            let o = photosplice_compose::spot::ink_over([p[0], p[1], p[2]], c, ink.solidity, k);
            p[..3].copy_from_slice(&o);
        }
    }
    from_linear.apply(&mut buf, 4);
    for (p, b) in px.iter_mut().zip(buf.chunks_exact(4)) {
        *p = [b[0].clamp(0.0, 1.0), b[1].clamp(0.0, 1.0), b[2].clamp(0.0, 1.0), p[3]];
    }
    Ok(())
}

/// Prints `inks` on `px`, the CMYK document `doc`'s own inks (`[C, M, Y, K, alpha]`, 1 = full
/// ink), in order: each ink separated into the document's CMYK, then laid over every ink
/// channel's dot-gained reflectance. Errors for other modes.
pub fn print_cmyk(doc: &Document, gamma: f32, px: &mut [[f32; 5]], inks: &[Ink<'_>]) -> Result<()> {
    use photosplice_compose::spot::{ink_coverage, ink_over, ink_reflectance, reflectance_ink};
    if doc.mode != ColorMode::Cmyk {
        return Err(EngineError::Other("CMYK spot inks are printed over CMYK documents".into()));
    }
    let space = photosplice_compose::cmyk_space(doc);
    let n = px.len();
    for ink in inks.iter().filter(|ink| ink.values.len() >= n) {
        let c = photosplice_color::convert::with_cmyk_space(space.as_ref(), || ink.color.in_mode(ColorMode::Cmyk)).c;
        let c: [f32; 4] = std::array::from_fn(|j| ink_reflectance(c[j], gamma));
        for (p, &v) in px.iter_mut().zip(ink.values) {
            let k = ink_coverage(v, gamma);
            if k <= 0.0 {
                continue;
            }
            for j in 0..4 {
                let o = ink_over([ink_reflectance(p[j], gamma); 3], [c[j]; 3], ink.solidity, k);
                p[j] = reflectance_ink(o[0], gamma);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use photosplice_color::SampleType;
    use photosplice_doc::Size;

    /// Kit 92, cyan ink at 50 % solidity over the mid-gray band (128): Reference's merged
    /// colours at density 0, 1/2 and 1.
    #[test]
    fn half_solid_cyan_over_gray_matches_reference() {
        let doc = Document::new("s", Size::new(3, 1), ColorMode::Rgb, SampleType::U8);
        let g = 128.0 / 255.0;
        let mut px = vec![[g, g, g, 1.0]; 3];
        let values = [0.0, 128.0 / 255.0, 1.0];
        let color = Color::rgb(0.0, 159.879_38 / 255.0, 220.066_15 / 255.0);
        print(&doc, photosplice_compose::spot::DOT_GAIN_20_GAMMA, &mut px, &[Ink { color, solidity: 0.5, values: &values }]).unwrap();
        let reference = [[128.0, 128.0, 128.0], [72.0, 128.0, 164.0], [0.0, 128.0, 176.0]];
        for (p, r) in px.iter().zip(reference) {
            for j in 0..3 {
                assert!((p[j] * 255.0 - r[j]).abs() <= 2.0, "{p:?} vs {r:?}");
            }
        }
    }

    #[test]
    fn other_modes_and_short_planes_are_refused_or_skipped() {
        let gray = Document::new("g", Size::new(1, 1), ColorMode::Grayscale, SampleType::U8);
        let ink = Ink { color: Color::BLACK, solidity: 0.0, values: &[1.0] };
        assert!(print(&gray, 1.732, &mut [[1.0; 4]], &[ink]).is_err());
        let rgb = Document::new("r", Size::new(2, 1), ColorMode::Rgb, SampleType::U8);
        let mut px = [[1.0; 4]; 2];
        print(&rgb, 1.732, &mut px, &[Ink { color: Color::BLACK, solidity: 0.0, values: &[1.0] }]).unwrap();
        assert_eq!(px, [[1.0; 4]; 2], "a plane shorter than the pixels is skipped");
    }

    /// Kit 93, an ink defined in CMYK (0/80/20/10) at half density: solid over 100 % magenta,
    /// transparent over the mixed band (30/60/20/20): Reference's merged ink amounts.
    #[test]
    fn cmyk_inks_match_reference() {
        let doc = Document::new("c", Size::new(1, 1), ColorMode::Cmyk, SampleType::U8);
        let color = Color { mode: ColorMode::Cmyk, c: [0.0, 0.8, 0.2, 0.1], alpha: 1.0 };
        let v = [128.0 / 255.0];
        let at = |p: [f32; 4], solidity: f32| {
            let mut px = [[p[0] / 255.0, p[1] / 255.0, p[2] / 255.0, p[3] / 255.0, 1.0]];
            print_cmyk(&doc, photosplice_compose::spot::DOT_GAIN_20_GAMMA, &mut px, &[Ink { color, solidity, values: &v }]).unwrap();
            px[0]
        };
        for (p, s, reference) in [([0.0, 255.0, 0.0, 0.0], 1.0, [0.0, 213.0, 35.0, 18.0]), ([77.0, 153.0, 51.0, 51.0], 0.0, [77.0, 200.0, 79.0, 65.0])] {
            let o = at(p, s);
            for j in 0..4 {
                assert!((o[j] * 255.0 - reference[j]).abs() <= 1.5, "{o:?} vs {reference:?}");
            }
            assert_eq!(o[4], 1.0, "alpha is left alone");
        }
        let rgb = Document::new("r", Size::new(1, 1), ColorMode::Rgb, SampleType::U8);
        assert!(print_cmyk(&rgb, 1.732, &mut [[0.0; 5]], &[Ink { color, solidity: 0.0, values: &v }]).is_err());
    }
}
