//! Camera Raw's Workflow Options (Preferences › Camera Raw): the colour space, bit depth and
//! resolution a raw file opens in once developed. The developer hands over 16-bit linear-gamut
//! ProPhoto; [`apply`] converts the document to the preferred space (with the Color Settings'
//! intent and black point compensation), depth and resolution, before it is shown, so opening
//! stays one step.

use photosplice_cms::Builtin;
use photosplice_color::SampleType;
use photosplice_doc::Document;

use crate::prefs::{RawColorSpace, RawDefaults, RawDepth};
use crate::{Result, Session};

/// The profile a Workflow Options colour space names.
fn profile(space: RawColorSpace) -> &'static photosplice_cms::Profile {
    match space {
        RawColorSpace::Srgb => Builtin::Srgb.profile(),
        RawColorSpace::AdobeRgb => Builtin::AdobeRgbCompat.profile(),
        RawColorSpace::ProPhoto => Builtin::ProPhotoCompat.profile(),
        RawColorSpace::DisplayP3 => Builtin::DisplayP3.profile(),
    }
}

/// `doc`, a raw file just developed, in Workflow Options' colour space, depth and resolution.
pub fn apply(defaults: &RawDefaults, intent: photosplice_cms::Intent, bpc: bool, doc: &mut Document) -> Result<()> {
    let dst = profile(defaults.color_space);
    let current = doc.icc_profile.as_deref().and_then(|b| photosplice_cms::Profile::parse(b).ok());
    if current.as_ref().is_none_or(|c| !c.same_colors(dst)) {
        crate::color_cmds::convert_document(doc, dst, intent, bpc)?;
    }
    let depth = match defaults.bit_depth {
        RawDepth::Eight => SampleType::U8,
        RawDepth::Sixteen => SampleType::U16,
    };
    crate::image_cmds::convert_document_depth(doc, depth);
    if defaults.resolution.is_finite() && defaults.resolution >= 1.0 {
        doc.resolution_dpi = defaults.resolution.min(10_000.0) as f32;
    }
    Ok(())
}

impl Session {
    /// [`apply`] with this session's preferences and Color Settings.
    pub fn apply_raw_workflow(&self, doc: &mut Document) -> Result<()> {
        apply(&self.prefs().raw_defaults, self.color.settings.intent(), self.color.settings.bpc, doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn developed() -> Document {
        let mut d = Document::new("raw", photosplice_doc::Size::new(4, 3), photosplice_color::ColorMode::Rgb, SampleType::U16);
        d.icc_profile = Some(std::sync::Arc::new(Builtin::ProPhotoCompat.profile().to_bytes().to_vec()));
        let mut l = photosplice_doc::Layer::raster("bg", d.pixel_format());
        l.surface_mut().unwrap().fill_rect(photosplice_geom::Rect::new(0, 0, 4, 3), &[0.6, 0.3, 0.2, 1.0]);
        d.layers.push(l);
        d
    }

    /// The defaults (Adobe RGB, 16 bits, 300 ppi) and an 8-bit sRGB 72 ppi choice reach the
    /// document; ProPhoto keeps the developer's pixels as they are.
    #[test]
    fn workflow_options_reach_the_developed_document() {
        let intent = photosplice_cms::Intent::RelativeColorimetric;
        let mut d = developed();
        apply(&RawDefaults::default(), intent, true, &mut d).unwrap();
        let p = photosplice_cms::Profile::parse(d.icc_profile.as_deref().unwrap()).unwrap();
        assert!(p.same_colors(Builtin::AdobeRgbCompat.profile()));
        assert_eq!((d.depth, d.resolution_dpi), (SampleType::U16, 300.0));
        let mut d = developed();
        let srgb8 = RawDefaults { color_space: RawColorSpace::Srgb, bit_depth: RawDepth::Eight, resolution: 72.0, ..RawDefaults::default() };
        apply(&srgb8, intent, true, &mut d).unwrap();
        assert!(photosplice_cms::Profile::parse(d.icc_profile.as_deref().unwrap()).unwrap().same_colors(Builtin::Srgb.profile()));
        assert_eq!((d.depth, d.resolution_dpi), (SampleType::U8, 72.0));
        assert_eq!(d.layers[0].surface().unwrap().format().sample, SampleType::U8);
        let mut d = developed();
        let before = d.layers[0].surface().unwrap().pixel(1, 1);
        apply(&RawDefaults { color_space: RawColorSpace::ProPhoto, ..RawDefaults::default() }, intent, true, &mut d).unwrap();
        assert_eq!(d.layers[0].surface().unwrap().pixel(1, 1), before);
        // A hostile resolution leaves the document's own.
        let mut d = developed();
        let r = d.resolution_dpi;
        apply(&RawDefaults { color_space: RawColorSpace::ProPhoto, resolution: f64::NAN, ..RawDefaults::default() }, intent, true, &mut d).unwrap();
        assert_eq!(d.resolution_dpi, r);
    }
}
